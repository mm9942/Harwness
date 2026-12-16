//! A genuine completed pair supplies the source. It cannot itself authorize a
//! cycle, and an admitted preview cannot outlive its original authority.

use std::sync::Mutex;

use harw_protocol::{
    ClientCaps, SessionPort as _,
    session_wire::HelloParams,
    uia::{
        AssistantCapability::{self, DelegateTasks, ObserveActivity},
        AssistantOwnerWorkReference,
    },
};
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};
use jiff::Timestamp;

use super::*;
use crate::{AssistantAdmission, AssistantDeliveryGuard};

const FULL: [AssistantCapability; 5] = [
    Discover,
    ReadConversation,
    SendMessage,
    ObserveActivity,
    DelegateTasks,
];

fn local_record(root: &Path) -> TestResult<PersonalUiaRecord> {
    let mut record = create_record(root)?;
    record.instance.scope.issuer = record.coordinator_node.clone();
    record.instance.scope.issuer_key_fingerprint = record.coordinator_key;
    Ok(record)
}

async fn completed_source(
    author: &Arc<HostConnection>,
    instance: AssistantInstanceRef,
    record: &PersonalUiaRecord,
) -> TestResult<AssistantOwnerWorkReference> {
    let client_request_id = ItemId::new();
    let (writer, user_message, assistant_message) =
        write_pair(author, record, &client_request_id, 0).await?;
    let text_digest = ContentDigest::of(b"hello");
    writer.complete_foreground_receipt(&user_message, &assistant_message, text_digest)?;
    Ok(AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance,
        config_revision: record.config_revision,
        client_request_id,
        user_message,
        assistant_message,
        text_digest,
    })
}

fn assert_fenced(
    client: &Arc<HostConnection>,
    source: &AssistantOwnerWorkReference,
    admission: &AssistantAdmission,
    delivery: &AssistantDeliveryGuard,
) {
    let mut effects = 0;
    assert!(
        client
            .with_current_personal_cycle(admission, source, || {
                effects += 1;
                Ok(())
            })
            .is_err()
    );
    assert!(
        delivery
            .release(&mut || {
                effects += 1;
                Ok(())
            })
            .is_err()
    );
    assert_eq!(effects, 0);
}

#[tokio::test]
async fn cycle_admission_requires_an_opted_in_owner_on_the_authoring_carrier() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = local_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let tablet = member("tablet", "owner", "tenant", 41)?;
    let (client, instance, grants) = mount(
        &fx.host,
        root.path(),
        &record,
        gate.clone(),
        std::slice::from_ref(&tablet),
    )
    .await?;
    let source = completed_source(&client, instance, &record).await?;
    let send = client
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    let author = send.member();
    let ordinary = grants.grant(
        author,
        Some(send.grant_revision()),
        Timestamp::MAX,
        &FULL[..4],
    )?;
    assert!(client.admit_personal_cycle(&source).await.is_err());
    grants.grant(author, Some(ordinary), Timestamp::MAX, &FULL)?;
    assert!(
        client
            .admit_persistent_uia(record.instance.instance_id.clone(), DelegateTasks)
            .await
            .is_err()
    );
    let send_only = client
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    assert!(
        client
            .with_current_personal_cycle(&send_only, &source, || Ok(()))
            .is_err()
    );

    // The tablet has identical grants for this account, but it did not send
    // the referenced message. A reconnected original device can request it.
    grants.grant(&tablet, None, Timestamp::MAX, &FULL)?;
    let other = visit(&fx.host, &tablet, 835, gate.clone()).await?;
    assert!(other.admit_personal_cycle(&source).await.is_err());
    let conversation = ClientCaps {
        steer: true,
        ..ClientCaps::OBSERVE
    };
    let owner = PermissionTier::Owner;
    for (tier, opt_in, requested, dedicated, allowed) in [
        (PermissionTier::Maintainer, true, conversation, true, false),
        (owner, false, conversation, true, false),
        (owner, true, ClientCaps::OBSERVE, true, false),
        (owner, true, conversation, false, false),
        (owner, true, conversation, true, true),
    ] {
        let mut identity = phone_identity(author, 836);
        identity.principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("device:{}", author.device),
            IngressSurface::Gateway,
            tier,
        );
        identity.caps.approve = opt_in;
        let mut phone = fx.host.connect(identity)?;
        phone.bind_transport_admission(Arc::new(|| true));
        if dedicated {
            phone.persistent_uia_client = Some(Arc::new(|| true));
            phone.bind_persistent_uia_send_gate(gate.clone())?;
            phone.bind_persistent_uia_delivery_gate(gate.clone())?;
        }
        let phone = Arc::new(phone);
        let hello = phone
            .hello(HelloParams {
                client_label: "personal cycle".into(),
                wire_minor: 1,
                requested_caps: Some(requested),
                features: Vec::new(),
            })
            .await?;
        assert!(!hello.granted.approve);
        let result = phone.admit_personal_cycle(&source).await;
        assert_eq!(result.is_ok(), allowed);
        if let Ok((admission, guard)) = result {
            assert!(
                client
                    .with_current_personal_cycle(&admission, &source, || Ok(()))
                    .is_err()
            );
            phone.with_current_personal_cycle(&admission, &source, || Ok(()))?;
            guard.release(&mut || Ok(()))?;
        }
    }
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn cycle_commit_and_delivery_recheck_source_grant_policy_and_epoch() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = local_record(root.path())?;
    let policy = Arc::new(Mutex::new(true));
    let live = Arc::clone(&policy);
    let gate: AssistantSendGate = Arc::new(move |effect| {
        let held = live.try_lock().map_err(|_| HostError::Revoked)?;
        if !*held {
            return Err(HostError::Revoked);
        }
        effect()
    });
    let (client, instance, grants) = mount(&fx.host, root.path(), &record, gate, &[]).await?;
    let source = completed_source(&client, instance, &record).await?;
    let author = client
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    let revision = grants.grant(
        author.member(),
        Some(author.grant_revision()),
        Timestamp::MAX,
        &FULL,
    )?;
    let (admission, pending) = client.admit_personal_cycle(&source).await?;
    let mut different = source.clone();
    different.text_digest = ContentDigest::of(b"changed text");
    assert!(
        client
            .with_current_personal_cycle(&admission, &different, || Ok(()))
            .is_err()
    );
    let mut wrong = source.clone();
    wrong.config_revision = source.config_revision.checked_add(1).ok_or("revision")?;
    assert!(client.admit_personal_cycle(&wrong).await.is_err());
    let mut changed = source.clone();
    changed.instance.coordinator.key_fingerprint = [88; 32];
    assert!(client.admit_personal_cycle(&changed).await.is_err());
    let mut effects = 0;
    client.with_current_personal_cycle(&admission, &source, || {
        assert!(policy.try_lock().is_err());
        effects += 1;
        Ok(())
    })?;
    pending.release(&mut || {
        assert!(policy.try_lock().is_err());
        effects += 1;
        Ok(())
    })?;
    assert_eq!(effects, 2);

    *policy.lock().map_err(|_| HostError::Revoked)? = false;
    assert_fenced(&client, &source, &admission, &pending);
    assert!(client.admit_personal_cycle(&source).await.is_err());
    *policy.lock().map_err(|_| HostError::Revoked)? = true;
    let ordinary = grants.grant(author.member(), Some(revision), Timestamp::MAX, &FULL[..4])?;
    assert_fenced(&client, &source, &admission, &pending);
    grants.grant(author.member(), Some(ordinary), Timestamp::MAX, &FULL)?;
    assert_fenced(&client, &source, &admission, &pending);

    let (fresh, reply) = client.admit_personal_cycle(&source).await?;
    let successor = SessionHost::open(
        HostConfig::new(fx._dir.path().to_owned()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    assert!(successor.epoch() > fx.host.epoch());
    assert_fenced(&client, &source, &fresh, &reply);
    assert!(client.admit_personal_cycle(&source).await.is_err());
    Ok(())
}

#[tokio::test]
async fn cycle_commit_and_private_release_refuse_a_replaced_catalog_record() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = local_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (client, instance, grants) = mount(&fx.host, root.path(), &record, gate, &[]).await?;
    let source = completed_source(&client, instance, &record).await?;
    let send = client
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    grants.grant(
        send.member(),
        Some(send.grant_revision()),
        Timestamp::MAX,
        &FULL,
    )?;
    let (admission, reply) = client.admit_personal_cycle(&source).await?;
    let mut changed = record.clone();
    changed.config_revision = record.config_revision.checked_add(1).ok_or("revision")?;
    changed.model_route.as_mut().ok_or("route")?.model = ModelId::try_from_str("model-b")?;
    PersonalUiaCatalog::open(&root.path().join("catalog"))?
        .compare_and_set(Some(record.config_revision), &changed)?;
    assert_fenced(&client, &source, &admission, &reply);
    assert!(client.admit_personal_cycle(&source).await.is_err());
    Ok(())
}
