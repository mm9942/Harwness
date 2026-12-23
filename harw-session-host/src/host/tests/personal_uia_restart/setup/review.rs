//! Exercise the review transport with real catalogue, member, device grant,
//! connection and response gates. Source evidence stays in the CLI provider.
use super::*;
use harw_protocol::{
    ClientCaps, SessionPort as _,
    session_wire::HelloParams,
    uia::{
        AssistantLearningAction as Action, AssistantLearningReply as Reply,
        AssistantLearningRequest as Query, AssistantLearningResult as Outcome,
    },
};

impl crate::AssistantLearningProvider for Provider {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Query,
        attached: &dyn Fn() -> bool,
    ) -> Result<(Reply, Box<dyn AssistantNotebookWitness>), HostError> {
        if !record.is_active()
            || !attached()
            || admission.member().device != self.device
            || admission.grant_revision() != request.grant_revision
        {
            return Err(HostError::Revoked);
        }
        let checked_at = Timestamp::now();
        let expires_at = checked_at
            .checked_add(jiff::SignedDuration::from_secs(60))
            .map_err(|_| HostError::Revoked)?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at,
            expires_at,
            persona_revision: 0,
            result: Outcome::Pending { rows: vec![] },
        };
        Ok((reply, Box::new(Witness(self.current.clone()))))
    }
}

async fn client(
    host: &SessionHost,
    owner: &VerifiedUserMembership,
    number: u32,
    gate: AssistantSendGate,
    approve: bool,
) -> TestResult<Arc<HostConnection>> {
    let mut identity = phone_identity(owner, number);
    identity.caps.approve = approve;
    let mut phone = host.connect(identity)?;
    phone.bind_transport_admission(Arc::new(|| true));
    phone.persistent_uia_client = Some(Arc::new(|| true));
    phone.bind_persistent_uia_delivery_gate(gate)?;
    let caps = ClientCaps {
        observe: true,
        steer: true,
        ..ClientCaps::NONE
    };
    let ack = phone
        .hello(HelloParams {
            client_label: "review".into(),
            wire_minor: 1,
            features: vec![],
            requested_caps: Some(caps),
        })
        .await?;
    assert_eq!(ack.granted, caps);
    Ok(Arc::new(phone))
}

#[tokio::test]
async fn learning_requires_separate_provider_active_grant_and_current_witness_at_each_write()
-> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let owner = member("tablet", "owner", "tenant", 41)?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (_, instance, grants) = mount(
        &fx.host,
        root.path(),
        &record,
        gate.clone(),
        std::slice::from_ref(&owner),
    )
    .await?;
    let provider = Arc::new(Provider {
        device: owner.device.clone(),
        calls: AtomicUsize::new(0),
        current: Arc::new(AtomicBool::new(true)),
    });
    fx.host
        .install_persistent_uia_presentation(provider.clone())?;
    fx.host.install_persistent_uia_workbench(provider.clone())?;
    assert!(!fx.host.persistent_uia_learning_available());
    fx.host.install_persistent_uia_learning(provider.clone())?;
    assert!(fx.host.persistent_uia_learning_available());
    assert!(!fx.host.persistent_uia_memory_available());
    assert!(!fx.host.persistent_uia_outreach_available());
    let grant_revision =
        grants.grant(&owner, None, Timestamp::MAX, &[Discover, ReadConversation])?;
    let mut query = Query {
        instance,
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        grant_revision,
        action: Action::List,
    };
    let phone = client(&fx.host, &owner, 930, gate.clone(), true).await?;
    assert!(phone.persistent_uia_learning(query.clone()).await.is_err());
    let current = grants.grant(
        &owner,
        Some(grant_revision),
        Timestamp::MAX,
        &[Discover, ReadConversation, SendMessage],
    )?;
    assert!(phone.persistent_uia_learning(query.clone()).await.is_err());
    query.grant_revision = current;
    let no_approval = client(&fx.host, &owner, 931, gate.clone(), false).await?;
    let observer = persona_revision::observer(&fx.host, &owner, 932, Some(gate)).await?;
    for denied in [&no_approval, &observer] {
        assert!(denied.persistent_uia_learning(query.clone()).await.is_err());
    }
    let mut wrong = query.clone();
    wrong.definition.digest = ContentDigest::of(b"other");
    assert!(phone.persistent_uia_learning(wrong).await.is_err());
    assert_eq!(provider.calls.load(Ordering::Acquire), 0);
    let (answer, guard) = phone.persistent_uia_learning(query.clone()).await?;
    answer.validate_for(&query)?;
    let mut attempts = 0;
    let mut release = || {
        attempts += 1;
        Ok(())
    };
    assert!(matches!(
        guard.try_release(&mut release),
        Ok(Poll::Ready(()))
    ));
    provider.current.store(false, Ordering::Release);
    assert!(guard.try_release(&mut release).is_err());
    provider.current.store(true, Ordering::Release);
    let (_, new_guard) = phone.persistent_uia_learning(query.clone()).await?;
    grants.grant(
        &owner,
        Some(current),
        Timestamp::MAX,
        &[Discover, ReadConversation],
    )?;
    assert!(new_guard.try_release(&mut release).is_err());
    assert_eq!(attempts, 1);
    assert!(phone.persistent_uia_learning(query).await.is_err());
    assert_eq!(provider.calls.load(Ordering::Acquire), 2);
    Ok(())
}
