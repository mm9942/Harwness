//! The ordinary snapshot stays unchanged. Reading a persona version is a
//! separate authenticated request, including the final private socket poll.

use std::sync::Mutex;

use harw_protocol::{
    ClientCaps, SessionPort as _,
    session_wire::HelloParams,
    uia::{
        AssistantAvailability,
        AssistantCapability::{self, DelegateTasks, ObserveActivity, ReadPersonaRevision},
        AssistantPersonaRevisionReply as Reply, AssistantPersonaRevisionRequest as Request,
        AssistantPresentationSnapshot,
    },
};
use jiff::Timestamp;

use super::*;
use crate::{AssistantDeliveryGuard, AssistantPresentationProvider};

const RIGHTS: [AssistantCapability; 2] = [Discover, ReadPersonaRevision];

struct Provider {
    record: PersonalUiaRecord,
    viewer: VerifiedUserMembership,
    reads: AtomicUsize,
    answer: Mutex<Option<Reply>>,
}

impl AssistantPresentationProvider for Provider {
    fn read_presentation(
        &self,
        instance: &AssistantInstanceRef,
        viewer: &VerifiedUserMembership,
        include_unread: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        assert!(viewer == &self.viewer);
        assert!(!include_unread);
        Ok(Some(AssistantPresentationSnapshot {
            instance: instance.clone(),
            display_name: "Studio".into(),
            description: None,
            avatar: None,
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: RIGHTS.to_vec(),
            unread_count: None,
        }))
    }

    fn persona_revision_available(&self) -> bool {
        true
    }

    fn read_persona_revision(
        &self,
        request: &Request,
        record: &PersonalUiaRecord,
        viewer: &VerifiedUserMembership,
    ) -> Result<Option<Reply>, HostError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        assert!(viewer == &self.viewer);
        assert!(record == &self.record);
        assert!(request.instance.key == record.instance);
        assert!(request.definition == record.definition);
        assert_eq!(request.config_revision, record.config_revision);
        Ok(self.answer.lock().map_err(|_| HostError::Revoked)?.clone())
    }
}

fn install(
    host: &SessionHost,
    record: &PersonalUiaRecord,
    viewer: &VerifiedUserMembership,
    instance: AssistantInstanceRef,
) -> TestResult<(Arc<Provider>, Request, Reply)> {
    let request = Request {
        instance: instance.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
    };
    let reply = Reply {
        instance,
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        display_name: "Studio".into(),
        persona_revision: 0,
    };
    let provider = Arc::new(Provider {
        record: record.clone(),
        viewer: viewer.clone(),
        reads: AtomicUsize::new(0),
        answer: Mutex::new(Some(reply.clone())),
    });
    assert!(!host.persistent_uia_persona_revision_available());
    host.install_persistent_uia_presentation(provider.clone())?;
    assert!(host.persistent_uia_persona_revision_available());
    Ok((provider, request, reply))
}

pub(super) async fn observer(
    host: &SessionHost,
    viewer: &VerifiedUserMembership,
    number: u32,
    gate: Option<AssistantSendGate>,
) -> TestResult<Arc<HostConnection>> {
    let mut client = host.connect(phone_identity(viewer, number))?;
    client.bind_transport_admission(Arc::new(|| true));
    client.persistent_uia_client = Some(Arc::new(|| true));
    if let Some(gate) = gate {
        client.bind_persistent_uia_delivery_gate(gate)?;
    }
    let hello = client
        .hello(HelloParams {
            client_label: "persona revision".into(),
            wire_minor: 1,
            requested_caps: Some(ClientCaps::OBSERVE),
            features: Vec::new(),
        })
        .await?;
    assert_eq!(hello.granted, ClientCaps::OBSERVE);
    Ok(Arc::new(client))
}

fn denied(guard: &AssistantDeliveryGuard) {
    let mut polls = 0;
    assert!(matches!(
        guard.try_release(&mut || {
            polls += 1;
            Ok(())
        }),
        Err(PortError::Revoked)
    ));
    assert_eq!(polls, 0);
}

#[tokio::test]
async fn persona_revision_needs_both_device_rights_and_an_exact_selection() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let reader = member("tablet", "owner", "tenant", 41)?;
    let sibling = member("other", "owner", "tenant", 42)?;
    let (_, instance, grants) = mount(
        &fx.host,
        root.path(),
        &record,
        gate.clone(),
        &[reader.clone(), sibling.clone()],
    )
    .await?;
    let (provider, request, expected) = install(&fx.host, &record, &reader, instance)?;
    let phone = observer(&fx.host, &reader, 835, Some(gate.clone())).await?;
    let prior = grants.grant(&reader, None, Timestamp::MAX, &[Discover])?;
    assert!(matches!(
        phone
            .read_persistent_uia_persona_revision(request.clone())
            .await,
        Err(HostError::NotFound)
    ));
    let revision = grants.grant(&reader, Some(prior), Timestamp::MAX, &RIGHTS)?;
    grants.grant(
        &sibling,
        None,
        Timestamp::MAX,
        &[
            Discover,
            ReadConversation,
            SendMessage,
            ObserveActivity,
            DelegateTasks,
        ],
    )?;
    let other = observer(&fx.host, &sibling, 836, Some(gate.clone())).await?;
    let ungated = observer(&fx.host, &reader, 837, None).await?;
    let conversation = visit(&fx.host, &reader, 838, gate).await?;
    for client in [&other, &ungated, &conversation] {
        assert!(
            client
                .read_persistent_uia_persona_revision(request.clone())
                .await
                .is_err()
        );
    }
    let id = record.instance.instance_id.clone();
    for capability in [ReadConversation, ObserveActivity] {
        assert!(
            phone
                .admit_persistent_uia(id.clone(), capability)
                .await
                .is_err()
        );
    }
    let presentation = phone.read_persistent_uia_presentation(id).await?;
    assert!(presentation.capabilities == [Discover]);
    let mut wrong_owner = request.clone();
    wrong_owner.instance.key.scope.user_id = "another".into();
    let mut wrong_pin = request.clone();
    wrong_pin.instance.coordinator.key_fingerprint = [88; 32];
    let mut changed = request.clone();
    changed.config_revision = record.config_revision.checked_add(1).ok_or("revision")?;
    let mut wrong_definition = request.clone();
    wrong_definition.definition.digest = ContentDigest::of(b"other definition");
    for invalid in [wrong_owner, wrong_pin, changed, wrong_definition] {
        assert!(matches!(
            phone.read_persistent_uia_persona_revision(invalid).await,
            Err(HostError::NotFound)
        ));
    }
    assert_eq!(provider.reads.load(Ordering::SeqCst), 0);
    let (base, delivery) = phone
        .read_persistent_uia_persona_revision(request.clone())
        .await?;
    assert!(base == expected);
    let mut sent = 0;
    delivery.release(&mut || {
        sent += 1;
        Ok(())
    })?;
    assert_eq!(sent, 1);

    // Regranting the same pair cannot revive an earlier private reply.
    let renewed = grants.grant(&reader, Some(revision), Timestamp::MAX, &RIGHTS)?;
    denied(&delivery);
    let (_, fresh) = phone
        .read_persistent_uia_persona_revision(request.clone())
        .await?;
    // Race a revocation between initial admission and the bound read.
    // The pending reply and the brand-new lookup must both be fenced.
    let device = reader.device.clone();
    let revoke: AssistantSendGate = Arc::new(move |effect| {
        grants.revoke(&device, renewed)?;
        effect()
    });
    let reconnect = observer(&fx.host, &reader, 839, Some(revoke)).await?;
    assert!(matches!(
        reconnect
            .read_persistent_uia_persona_revision(request.clone())
            .await,
        Err(HostError::Revoked)
    ));
    denied(&fresh);
    assert!(
        phone
            .read_persistent_uia_persona_revision(request)
            .await
            .is_err()
    );
    assert_eq!(provider.reads.load(Ordering::SeqCst), 2);
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn persona_revision_refuses_unbound_replies_and_fences_catalog_and_epoch() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let reader = member("tablet", "owner", "tenant", 41)?;
    let readers = std::slice::from_ref(&reader);
    let (_, instance, grants) =
        mount(&fx.host, root.path(), &record, gate.clone(), readers).await?;
    let (provider, request, mut current) = install(&fx.host, &record, &reader, instance)?;
    grants.grant(&reader, None, Timestamp::MAX, &RIGHTS)?;
    let old = observer(&fx.host, &reader, 835, Some(gate.clone())).await?;
    let mut misbound = current.clone();
    misbound.instance.coordinator.key_fingerprint = [59; 32];
    let mut unsafe_name = current.clone();
    unsafe_name.display_name.clear();
    for invalid in [None, Some(misbound), Some(unsafe_name)] {
        *provider.answer.lock().map_err(|_| HostError::Revoked)? = invalid;
        assert!(matches!(
            old.read_persistent_uia_persona_revision(request.clone())
                .await,
            Err(HostError::NotFound)
        ));
    }
    current.persona_revision = 7;
    *provider.answer.lock().map_err(|_| HostError::Revoked)? = Some(current.clone());
    let (reply, delivery) = old
        .read_persistent_uia_persona_revision(request.clone())
        .await?;
    assert!(reply == current);
    delivery.release(&mut || Ok(()))?;

    let next = SessionHost::open(
        HostConfig::new(fx._dir.path().to_owned()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    assert!(next.epoch() > fx.host.epoch());
    assert!(!fx.host.persistent_uia_persona_revision_available());
    denied(&delivery);
    assert!(matches!(
        old.read_persistent_uia_persona_revision(request.clone())
            .await,
        Err(HostError::Revoked)
    ));
    let (_, instance, _) = mount(&next, root.path(), &record, gate.clone(), readers).await?;
    let (provider, fresh, _) = install(&next, &record, &reader, instance)?;
    let phone = observer(&next, &reader, 836, Some(gate)).await?;
    assert!(matches!(
        phone.read_persistent_uia_persona_revision(request).await,
        Err(HostError::NotFound)
    ));
    assert_eq!(provider.reads.load(Ordering::SeqCst), 0);
    let (_, delivery) = phone
        .read_persistent_uia_persona_revision(fresh.clone())
        .await?;
    delivery.release(&mut || Ok(()))?;
    let mut changed = record.clone();
    changed.config_revision = record.config_revision.checked_add(1).ok_or("revision")?;
    PersonalUiaCatalog::open(&root.path().join("catalog"))?
        .compare_and_set(Some(record.config_revision), &changed)?;
    denied(&delivery);
    assert!(
        phone
            .read_persistent_uia_persona_revision(fresh)
            .await
            .is_err()
    );
    assert_eq!(provider.reads.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn persona_revision_has_no_fallback_to_a_legacy_presentation() -> TestResult {
    struct Legacy;
    impl AssistantPresentationProvider for Legacy {
        fn read_presentation(
            &self,
            _: &AssistantInstanceRef,
            _: &VerifiedUserMembership,
            _: bool,
        ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
            Err(HostError::Revoked)
        }
    }

    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let reader = member("tablet", "owner", "tenant", 41)?;
    let (_, instance, grants) = mount(
        &fx.host,
        root.path(),
        &record,
        gate.clone(),
        std::slice::from_ref(&reader),
    )
    .await?;
    fx.host
        .install_persistent_uia_presentation(Arc::new(Legacy))?;
    assert!(fx.host.persistent_uia_history_available());
    assert!(!fx.host.persistent_uia_persona_revision_available());
    grants.grant(&reader, None, Timestamp::MAX, &RIGHTS)?;
    let phone = observer(&fx.host, &reader, 835, Some(gate)).await?;
    let request = Request {
        instance,
        config_revision: record.config_revision,
        definition: record.definition,
    };
    assert!(matches!(
        phone.read_persistent_uia_persona_revision(request).await,
        Err(HostError::NotFound)
    ));
    Ok(())
}
