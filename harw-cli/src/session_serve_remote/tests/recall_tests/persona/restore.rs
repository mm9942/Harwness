//! Exercise the real owner commands and disk-backed disclosure check without Tor.

use crate::{
    personal_uia_grant::Target,
    personal_uia_memory::{PERSONA_DISCLOSURE_SLOT, RecallDirectory},
};

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_persona_requires_fresh_review_even_for_identical_fields() -> TestResult {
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
    let _socket = owner_socket(&home, &gateway)?;
    RecordStore::new(&remote.join("host")).next_epoch()?;
    let sender = Target::open(&home, &a, None).await?;
    let peer = Target::open(&home, &b, None).await?;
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
    let permissions =
        |target: &Target| target.with_current_catalog(|_, _| target.current_send_grant());
    let before = [permissions(&sender)?, permissions(&peer)?];

    let mounted = RecallDirectory::new(state.clone(), Arc::new(open_private(&state)?));
    let snapshot = mounted.current_persona(&record)?;
    assert_eq!(snapshot.revision, 0);
    let deadline = Timestamp::now()
        .checked_add(SignedDuration::from_secs(300))?
        .to_string();
    let grant = grant_args(&deadline);
    let initial = owner_cli(&home, &first.id, &grant).await?;
    let confirm = with_confirmation(&grant, &initial)?;
    assert!(owner_cli(&home, &second.id, &confirm).await.is_err());
    let applied = owner_cli(&home, &first.id, &confirm).await?;
    assert_eq!(applied["state"], "applied");
    let disclosure = || mounted.with_current_disclosure(&a, PERSONA_DISCLOSURE_SLOT, |_| Ok(()));
    let old = disclosure()?;
    mounted.revalidate_persona_disclosure(&record, &snapshot, &old, |_| Ok(()))?;
    // Preview a renewal *after* publishing the grant. Its disclosure slot,
    // sender, processor, expiry and effective fields stay identical on restore.
    let pending = owner_cli(&home, &first.id, &grant).await?;
    let stale = with_confirmation(&grant, &pending)?;

    let path = root.path().join("rename.json");
    fs::write(
        &path,
        serde_json::to_vec(&json!({"name": {"set": REVISION_ONE_NAME}}))?,
    )?;
    let patch = path.to_str().ok_or("test patch path is not UTF-8")?;
    let edit = ["edit", "--patch", patch, "--allow-discover-readership"];
    let preview = owner_cli(&home, &first.id, &edit).await?;
    let rename = with_confirmation(&edit, &preview)?;
    assert!(owner_cli(&home, &second.id, &rename).await.is_err());
    owner_cli(&home, &first.id, &rename).await?;
    let renamed = owner_cli(&home, &second.id, &["show"]).await?;
    assert_eq!(renamed["persona_revision"], 1);
    assert_eq!(renamed["projection"]["name"], REVISION_ONE_NAME);
    assert_eq!(
        renamed["definition"],
        serde_json::to_value(&record.definition)?
    );
    assert_eq!(renamed["config_revision"], record.config_revision.get());
    assert_eq!(mounted.current_persona(&record)?.revision, 1);

    let restore = ["restore", "--revision", "0", "--allow-discover-readership"];
    let review = owner_cli(&home, &second.id, &restore).await?;
    let rollback = with_confirmation(&restore, &review)?;
    let unacknowledged = owner_cli(&home, &second.id, &restore[..3]).await?;
    assert_eq!(unacknowledged["name_visible_to_discover"], true);
    let unacknowledged = with_confirmation(&restore[..3], &unacknowledged)?;
    assert!(owner_cli(&home, &second.id, &unacknowledged).await.is_err());
    assert!(owner_cli(&home, &first.id, &rollback).await.is_err());
    let restored = owner_cli(&home, &second.id, &rollback).await?;
    assert_eq!(restored["persona_revision"], 2);
    assert!(owner_cli(&home, &second.id, &rollback).await.is_err());
    let visible = owner_cli(&home, &first.id, &["show"]).await?;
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
    assert!(owner_cli(&home, &first.id, &stale).await.is_err());
    let fresh = owner_cli(&home, &first.id, &grant).await?;
    assert_eq!(fresh["persona_revision"], 2);
    assert_eq!(fresh["revision"], pending["revision"]);
    assert_eq!(fresh["projection"], pending["projection"]);
    assert_eq!(fresh["processor_route"], pending["processor_route"]);
    assert_eq!(fresh["expires_at"], pending["expires_at"]);
    assert_ne!(fresh["disclosure_digest"], pending["disclosure_digest"]);
    let renewed = owner_cli(&home, &first.id, &with_confirmation(&grant, &fresh)?).await?;
    assert_eq!(renewed["state"], "applied");
    let current = disclosure()?;
    assert!(current.fact_digest != old.fact_digest);
    assert_eq!(
        serde_json::to_value(current.fact_digest)?,
        fresh["disclosure_digest"]
    );
    mounted.revalidate_persona_disclosure(&record, &latest, &current, |_| Ok(()))?;
    assert_eq!([permissions(&sender)?, permissions(&peer)?], before);
    assert!(matches!(
        model.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}
