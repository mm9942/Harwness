//! Exercise the real owner commands and disk-backed disclosure check without Tor.

use harw_session_host::{
    AssistantPresentationProvider, approvals::MemoryApprovals, replay::MemoryTranscripts,
};

use crate::{
    personal_uia_grant::Target,
    personal_uia_memory::{PERSONA_DISCLOSURE_SLOT, RecallDirectory},
    session_serve_remote::personal_uia::{
        FLEET_FILE, MountedServices, load_profile, mount_services,
    },
};

use super::*;

// Reuse the compiled definition, but give the second UIA its own instance,
// session and storage slot. Only the peer receives Discover for this one.
fn add_sibling(remote: &Path, original: &PersonalUiaRecord) -> TestResult<PersonalUiaRecord> {
    let mut sibling = original.clone();
    sibling.instance.instance_id = AssistantInstanceId::parse("persona-sibling")?;
    sibling.canonical_session = SessionId::new();
    sibling.model_route = None;
    let profile = load_profile(&open_private(remote)?)?;
    let slot = profile.slot_for_provisioning(&sibling.instance)?;
    let state = remote.join(STORE);
    let path = state.join(slot.relative_root(&sibling.instance)?);
    for dir in [
        &state.join("instances"),
        &path,
        &path.join("grants"),
        &path.join("transcripts"),
    ] {
        private_dir(dir)?;
    }
    PersonalUiaCatalog::open(&state.join("catalog"))?.compare_and_set(None, &sibling)?;
    fixture_key(
        &remote.join(FLEET_FILE),
        &profile.encode_additional(&sibling.instance)?,
    )?;
    Ok(sibling)
}

// Exercise the installed reader and the real membership-backed device grants
// locally. Only the separate live Onion test exercises transport admission.
struct Gateway {
    host: SessionHost,
    services: MountedServices,
}

impl Gateway {
    fn open(remote: &Path, home: &Path, gateway: &TestNode) -> TestResult<Self> {
        let host = SessionHost::open(
            HostConfig::new(remote.join("host")),
            Arc::new(NoopDriver),
            Arc::new(MemoryTranscripts::new()),
            Arc::new(MemoryApprovals::new()),
        )?;
        let registry = Arc::new(Registry::open(remote.to_path_buf())?);
        host.install_user_memberships(registry.clone())?;
        let services = mount_services(
            &host,
            remote,
            home,
            &gateway.id,
            &gateway.identity.public_key,
            registry,
            None,
        )?
        .ok_or("missing mounted Persona services")?;
        assert!(host.persistent_uia_discovery_available());
        Ok(Self { host, services })
    }

    fn assert_name(&self, device: &Target, expected: &str) -> TestResult {
        let record = device.record();
        let viewer = device.member();
        let instance = self
            .services
            .grants
            .mounted_instances()
            .ok_or("missing mounted directory")?
            .into_iter()
            .find(|instance| instance.key == record.instance)
            .ok_or("missing mounted instance")?;
        assert_eq!(instance.coordinator.epoch.get(), self.host.epoch());
        assert_eq!(instance.coordinator.node, record.coordinator_node);
        assert_eq!(instance.coordinator.key_fingerprint, record.coordinator_key);
        let grant = self
            .services
            .grants
            .current_grant(&instance, viewer)?
            .ok_or("missing live peer grant")?;
        assert!(grant.member == *viewer && grant.instance == instance);
        assert!(grant.capabilities.contains(&AssistantCapability::Discover));
        assert!(grant.expires_at > Timestamp::now());
        let row = self
            .services
            .presentation
            .read_presentation(&instance, viewer, false)?
            .ok_or("missing mounted presentation")?;
        row.validate()?;
        assert!(row.instance == instance && row.definition == record.definition);
        assert_eq!(row.config_revision, record.config_revision);
        assert_eq!(row.display_name, expected);
        assert_eq!(row.capabilities, [AssistantCapability::Discover]);
        assert!(row.description.is_none() && row.unread_count.is_none() && row.avatar.is_none());
        Ok(())
    }
}

fn compiled_rights(home: &Path, profile: &Path) -> TestResult<Value> {
    let policy = crate::personal_uia_recall::ProcessorRoutePolicy::new(home, profile)?;
    let (_, definitions, _) = harw_runtime::load_config_with_agents(policy.spec())?;
    let executable = definitions
        .executable_agents
        .get(DEFINITION)
        .ok_or("missing executable Persona definition")?;
    Ok(json!({
        "snapshot": executable.snapshot_id().to_string(),
        "authority": executable.authority(),
        "admitted": executable.tool_surface().admitted(),
        "forbidden": executable.tool_surface().forbidden(),
        "depth": executable.spawn_contract().max_depth(),
        "children": executable.spawn_contract().child_orchestrators(),
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_restore_after_restart_rejects_stale_base_and_preserves_rights() -> TestResult {
    Box::pin(run_gateway_fixture(Exercise::Historical)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_persona_requires_fresh_review_even_for_identical_fields() -> TestResult {
    Box::pin(run_gateway_fixture(Exercise::Persona)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_skips_only_absent_catalog_slots_on_restart() -> TestResult {
    Box::pin(run_gateway_fixture(Exercise::MissingSibling)).await
}

mod events;

enum Exercise {
    EventRoster,
    Persona,
    Historical,
    MissingSibling,
}

async fn run_gateway_fixture(exercise: Exercise) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("Persona fixture requires the default profile".into());
    }
    let mut model = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, model.address)?;
    let gateway = wrapped_node("persona-gateway", 40)?;
    let first = wrapped_node("persona-first", 41)?;
    let second = wrapped_node("persona-second", 42)?;
    let outsider = wrapped_node("persona-outsider", 43)?;
    let a = DeviceId::try_from_str(first.id.as_str())?;
    let b = DeviceId::try_from_str(second.id.as_str())?;
    let tenant = TenantId::try_from_str("persona-tenant")?;
    let remote = profile
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    let state = remote.join(STORE);
    for path in [
        &remote,
        &remote.join("host"),
        &state,
        &state.join("catalog"),
        &state.join("grants"),
        &state.join("transcripts"),
    ] {
        private_dir(path)?;
    }
    enroll_devices(
        &remote,
        &tenant,
        &[
            (&first, a.clone(), OWNER, 1),
            (&second, b.clone(), OWNER, 2),
            (
                &outsider,
                DeviceId::try_from_str(outsider.id.as_str())?,
                OTHER_OWNER,
                3,
            ),
        ],
    )?;
    let (_, record) = publish_catalog(&home, &profile, &state, &gateway, &tenant)?;
    fixture_key(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    let sibling = add_sibling(&remote, &record)?;
    let _socket = owner_socket(&home, &gateway)?;
    let initial_host = Gateway::open(&remote, &home, &gateway)?;
    let primary = record.instance.instance_id.as_str();
    let run = async |device: &NodeId, action: &[&str]| {
        let args = [&["--instance", primary][..], action].concat();
        owner_cli(&home, device, &args).await
    };
    let sender = Target::open(&home, &a, Some(primary)).await?;
    let peer = Target::open(&home, &b, Some(primary)).await?;
    let other = Target::open(&home, &b, Some(sibling.instance.instance_id.as_str())).await?;
    let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
    for target in [&sender, &peer] {
        target.apply_fixture_grant(
            expiry,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
        )?;
    }
    other.apply_fixture_grant(expiry, &[AssistantCapability::Discover])?;
    initial_host.assert_name(&peer, PERSONA_NAME)?;
    initial_host.assert_name(&other, PERSONA_NAME)?;
    if matches!(exercise, Exercise::EventRoster) {
        return events::exercise(initial_host, &remote, &record, &sibling).await;
    }
    if matches!(exercise, Exercise::MissingSibling) {
        assert!(initial_host.host.persistent_uia_history_available());
        // Assignments stay readable and can end without a mounted DoD owner.
        assert!(initial_host.host.persistent_uia_defense_available());
        drop(initial_host);
        // Keep the roster, reverse mapping and both real device grants intact.
        let name = ContentDigest::of(&serde_json::to_vec(&sibling.instance)?);
        let path = state.join("catalog").join(format!("{name}.json"));
        let original = fs::read(&path)?;
        fs::remove_file(&path)?;
        let partial = Gateway::open(&remote, &home, &gateway)?;
        partial.assert_name(&peer, PERSONA_NAME)?;
        assert!(partial.host.persistent_uia_history_available());
        let directory = partial
            .services
            .grants
            .mounted_instances()
            .ok_or("missing partial directory")?;
        let [only] = directory.as_slice() else {
            return Err("unexpected partial roster".into());
        };
        assert!(only.key == record.instance);
        let omitted = AssistantInstanceRef {
            key: sibling.instance.clone(),
            coordinator: only.coordinator.clone(),
        };
        fixture_key(&path, &original)?;
        assert!(
            partial
                .services
                .grants
                .current_grant(&omitted, other.member())?
                .is_none()
        );
        drop(partial);

        // A misplaced or damaged record must still fail closed.
        let mut wrong: Value = serde_json::from_slice(&original)?;
        wrong["record"]["coordinator_key"] = serde_json::to_value([9u8; 32])?;
        fs::write(&path, serde_json::to_vec(&wrong)?)?;
        assert!(Gateway::open(&remote, &home, &gateway).is_err());
        fs::write(&path, b"{")?;
        assert!(Gateway::open(&remote, &home, &gateway).is_err());

        fs::write(&path, original)?;
        let recovered = Gateway::open(&remote, &home, &gateway)?;
        recovered.assert_name(&peer, PERSONA_NAME)?;
        recovered.assert_name(&other, PERSONA_NAME)?;
        assert!(recovered.host.persistent_uia_history_available());
        return Ok(());
    }

    let permissions =
        |target: &Target| target.with_current_catalog(|_, _| target.current_send_grant());
    let before = [permissions(&sender)?, permissions(&peer)?];
    let compiled = compiled_rights(&home, &profile)?;
    assert_eq!(compiled["snapshot"], record.definition.digest.to_string());

    let mounted = RecallDirectory::new(state.clone(), Arc::new(open_private(&state)?));
    let snapshot = mounted.current_persona(&record)?;
    assert_eq!(snapshot.revision, 0);
    let deadline = Timestamp::now()
        .checked_add(SignedDuration::from_secs(300))?
        .to_string();
    let grant = grant_args(&deadline);
    let initial = run(&first.id, &grant).await?;
    let confirm = with_confirmation(&grant, &initial)?;
    assert!(run(&second.id, &confirm).await.is_err());
    let applied = run(&first.id, &confirm).await?;
    assert_eq!(applied["state"], "applied");
    let disclosure = || mounted.with_current_disclosure(&a, PERSONA_DISCLOSURE_SLOT, |_| Ok(()));
    let old = disclosure()?;
    mounted.revalidate_persona_disclosure(&record, &snapshot, &old, |_| Ok(()))?;
    // Preview a renewal *after* publishing the grant. Its disclosure slot,
    // sender, processor, expiry and effective fields stay identical on restore.
    let pending = run(&first.id, &grant).await?;
    let stale = with_confirmation(&grant, &pending)?;

    let path = root.path().join("rename.json");
    fs::write(
        &path,
        serde_json::to_vec(&json!({"name": {"set": REVISION_ONE_NAME}}))?,
    )?;
    let patch = path.to_str().ok_or("test patch path is not UTF-8")?;
    let edit = ["edit", "--patch", patch, "--allow-discover-readership"];
    let preview = run(&first.id, &edit).await?;
    let rename = with_confirmation(&edit, &preview)?;
    assert!(run(&outsider.id, &["show"]).await.is_err());
    assert!(run(&outsider.id, &rename).await.is_err());
    assert!(run(&second.id, &rename).await.is_err());
    initial_host.assert_name(&peer, PERSONA_NAME)?;
    let changed = run(&first.id, &rename).await?;
    assert_eq!(changed["previous_persona_revision"], 0);
    assert_eq!(changed["persona_revision"], 1);
    assert!(run(&first.id, &rename).await.is_err());
    let renamed = run(&second.id, &["show"]).await?;
    assert_eq!(renamed["persona_revision"], 1);
    assert_eq!(renamed["projection"]["name"], REVISION_ONE_NAME);
    assert_eq!(
        renamed["definition"],
        serde_json::to_value(&record.definition)?
    );
    assert_eq!(renamed["config_revision"], record.config_revision.get());
    assert_eq!(mounted.current_persona(&record)?.revision, 1);
    initial_host.assert_name(&peer, REVISION_ONE_NAME)?;
    initial_host.assert_name(&other, PERSONA_NAME)?;

    let epoch = initial_host.host.epoch();
    drop(initial_host);
    let restarted = Gateway::open(&remote, &home, &gateway)?;
    assert!(restarted.host.epoch() > epoch);
    restarted.assert_name(&peer, REVISION_ONE_NAME)?;
    restarted.assert_name(&other, PERSONA_NAME)?;
    let after_restart = run(&second.id, &["show"]).await?;
    assert_eq!(after_restart["persona_revision"], 1);
    assert_eq!(after_restart["projection"], renamed["projection"]);

    let restore = ["restore", "--revision", "0", "--allow-discover-readership"];
    let review = run(&second.id, &restore).await?;
    let rollback = with_confirmation(&restore, &review)?;
    let unacknowledged = run(&second.id, &restore[..3]).await?;
    assert_eq!(unacknowledged["name_visible_to_discover"], true);
    let unacknowledged = with_confirmation(&restore[..3], &unacknowledged)?;
    assert!(run(&second.id, &unacknowledged).await.is_err());
    assert!(run(&first.id, &rollback).await.is_err());
    if matches!(exercise, Exercise::Historical) {
        // Even a compiled name hidden by the override is part of the reviewed base.
        let definition = profile.join("agents/fixture-uia/definition.toml");
        let original = fs::read_to_string(&definition)?;
        let altered = original.replace(PERSONA_NAME, "another installed name");
        assert_ne!(original, altered);
        fs::write(&definition, altered)?;
        assert_ne!(
            compiled_rights(&home, &profile)?["snapshot"],
            compiled["snapshot"]
        );
        assert!(run(&second.id, &rollback).await.is_err());
        assert_eq!(mounted.current_persona(&record)?.revision, 1);
        fs::write(&definition, original)?;
        assert_eq!(run(&second.id, &restore).await?, review);

        // A mixed patch must not even preview the otherwise legal rename.
        let next_name = "second reviewed name";
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "name": {"set": next_name}, "permissions": {"set": "unexpected"},
            }))?,
        )?;
        assert!(run(&first.id, &edit).await.is_err());
        fs::write(
            &path,
            serde_json::to_vec(&json!({"name": {"set": next_name}}))?,
        )?;
        let next = run(&first.id, &edit).await?;
        assert_eq!(next["previous_persona_revision"], 1);
        let changed = run(&first.id, &with_confirmation(&edit, &next)?).await?;
        assert_eq!(changed["persona_revision"], 2);
        restarted.assert_name(&peer, next_name)?;
        assert!(run(&second.id, &rollback).await.is_err());

        let prior = ["restore", "--revision", "1", "--allow-discover-readership"];
        let pending = run(&second.id, &prior).await?;
        assert_eq!(pending["previous_persona_revision"], 2);
        assert_eq!(pending["previous"]["name"], next_name);
        assert_eq!(pending["proposed"], renamed["projection"]);
        let confirm = with_confirmation(&prior, &pending)?;
        assert!(run(&outsider.id, &confirm).await.is_err());
        assert!(run(&first.id, &confirm).await.is_err());
        let reverted = run(&second.id, &confirm).await?;
        assert_eq!(reverted["state"], "stored");
        assert_eq!(reverted["restore_source"], 1);
        assert_eq!(reverted["persona_revision"], 3);
        restarted.assert_name(&sender, REVISION_ONE_NAME)?;
        assert_eq!(compiled_rights(&home, &profile)?, compiled);

        let epoch = restarted.host.epoch();
        drop(restarted);
        let reopened = Gateway::open(&remote, &home, &gateway)?;
        assert!(reopened.host.epoch() > epoch);
        reopened.assert_name(&peer, REVISION_ONE_NAME)?;
        reopened.assert_name(&other, PERSONA_NAME)?;
        let visible = run(&first.id, &["show"]).await?;
        assert_eq!(visible["persona_revision"], 3);
        assert_eq!(visible["projection"], renamed["projection"]);

        // The same device sees the same before/after fields as at revision one.
        // The intervening edit and restoration still invalidate its old review.
        let fresh = run(&second.id, &restore).await?;
        assert_eq!(fresh["previous"], review["previous"]);
        assert_eq!(fresh["proposed"], review["proposed"]);
        assert_ne!(fresh["confirmation"], review["confirmation"]);
        assert!(run(&second.id, &rollback).await.is_err());
        assert_eq!(run(&first.id, &["show"]).await?, visible);

        let approved = with_confirmation(&restore, &fresh)?;
        let base = run(&second.id, &approved).await?;
        assert_eq!(base["previous_persona_revision"], 3);
        assert_eq!(base["persona_revision"], 4);
        assert_eq!(base["restore_source"], 0);
        assert_eq!(base["proposed"], initial["projection"]);
        reopened.assert_name(&sender, PERSONA_NAME)?;
        reopened.assert_name(&peer, PERSONA_NAME)?;
        assert_eq!(mounted.current_persona(&record)?.revision, 4);
        assert_eq!([permissions(&sender)?, permissions(&peer)?], before);
        assert!(matches!(
            permissions(&other),
            Err(harw_session_host::HostError::Revoked)
        ));
        assert_eq!(compiled_rights(&home, &profile)?, compiled);
        assert!(matches!(
            mounted.revalidate_persona_disclosure(&record, &snapshot, &old, |_| Ok(())),
            Err(harw_session_host::HostError::Revoked)
        ));
        assert!(matches!(
            model.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        return Ok(());
    }

    let restored = run(&second.id, &rollback).await?;
    assert_eq!(restored["persona_revision"], 2);
    assert_eq!(restored["previous_persona_revision"], 1);
    assert_eq!(restored["restore_source"], 0);
    restarted.assert_name(&sender, PERSONA_NAME)?;
    restarted.assert_name(&peer, PERSONA_NAME)?;
    restarted.assert_name(&other, PERSONA_NAME)?;
    let other_state = owner_cli(
        &home,
        &second.id,
        &["--instance", sibling.instance.instance_id.as_str(), "show"],
    )
    .await?;
    assert_eq!(other_state["persona_revision"], 0);
    assert_eq!(other_state["projection"], initial["projection"]);
    assert!(run(&second.id, &rollback).await.is_err());
    let visible = run(&first.id, &["show"]).await?;
    assert_eq!(visible["persona_revision"], 2);
    assert_eq!(visible["projection"], initial["projection"]);
    assert_eq!(visible["definition"], renamed["definition"]);
    assert_eq!(visible["config_revision"], renamed["config_revision"]);

    let latest = mounted.current_persona(&record)?;
    assert_eq!(latest.revision, 2);
    assert!(latest.fields == snapshot.fields);
    assert!(disclosure()? == old);
    assert!(matches!(
        mounted.revalidate_persona_disclosure(&record, &snapshot, &old, |_| Ok(())),
        Err(harw_session_host::HostError::Revoked)
    ));
    assert!(run(&first.id, &stale).await.is_err());
    let fresh = run(&first.id, &grant).await?;
    assert_eq!(fresh["persona_revision"], 2);
    assert_eq!(fresh["revision"], pending["revision"]);
    assert_eq!(fresh["projection"], pending["projection"]);
    assert_eq!(fresh["processor_route"], pending["processor_route"]);
    assert_eq!(fresh["expires_at"], pending["expires_at"]);
    assert_ne!(fresh["disclosure_digest"], pending["disclosure_digest"]);
    let renewed = run(&first.id, &with_confirmation(&grant, &fresh)?).await?;
    assert_eq!(renewed["state"], "applied");
    let current = disclosure()?;
    assert!(current.fact_digest != old.fact_digest);
    assert_eq!(
        serde_json::to_value(current.fact_digest)?,
        fresh["disclosure_digest"]
    );
    mounted.revalidate_persona_disclosure(&record, &latest, &current, |_| Ok(()))?;
    assert_eq!([permissions(&sender)?, permissions(&peer)?], before);
    assert_eq!(compiled_rights(&home, &profile)?, compiled);
    assert!(matches!(
        model.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}
