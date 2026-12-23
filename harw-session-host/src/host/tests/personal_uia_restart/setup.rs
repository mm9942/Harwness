//! Independent setup reader under the real grant store, delivery gates and epoch.
mod review;

use super::*;
use crate::{
    AssistantAdmission, AssistantNotebookWitness, AssistantPresentationProvider,
    AssistantSetupProjection, AssistantSetupProvider,
};
use harw_protocol::uia::{
    AssistantPresentationSnapshot, AssistantSetupExtendedHealth, AssistantSetupHandoff,
    AssistantSetupHealth, AssistantSetupHealthCheck, AssistantSetupHealthReason,
    AssistantSetupHealthRow, AssistantSetupHealthState, AssistantSetupRequest,
};
use jiff::Timestamp;
use std::{sync::atomic::AtomicBool, task::Poll};

struct Provider {
    device: DeviceId,
    calls: AtomicUsize,
    current: Arc<AtomicBool>,
}

impl AssistantPresentationProvider for Provider {
    fn read_presentation(
        &self,
        _: &AssistantInstanceRef,
        _: &VerifiedUserMembership,
        _: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        Err(HostError::NotFound)
    }
}

struct Witness(Arc<AtomicBool>);

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if self.0.load(Ordering::Acquire) {
            transmit()
        } else {
            Err(PortError::Revoked)
        }
    }
}

impl AssistantSetupProvider for Provider {
    fn read_setup(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Result<AssistantSetupProjection, HostError> {
        assert!(record.is_active());
        assert!(admission.instance().key == record.instance);
        if admission.member().device != self.device {
            return Err(HostError::Revoked);
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(AssistantSetupProjection {
            handoff: Some(AssistantSetupHandoff {
                handed_off_at: Timestamp::UNIX_EPOCH,
                steps: None,
                health: Some(AssistantSetupHealth {
                    observed_at: Timestamp::UNIX_EPOCH,
                    local_configuration_valid: true,
                    auth_file_private: true,
                    local_storage_ready: true,
                    configured_model_available: true,
                    configured_uia_installed: true,
                    extended: Some(AssistantSetupExtendedHealth {
                        rows: vec![AssistantSetupHealthRow {
                            check: AssistantSetupHealthCheck::GatewayService,
                            state: AssistantSetupHealthState::Pass,
                            reason: AssistantSetupHealthReason::Running,
                        }],
                        expires_within: None,
                        latest_version: None,
                    }),
                }),
                proposal: Some(harw_protocol::uia::AssistantSetupProposal::SelectUia {
                    expires_at: Timestamp::from_second(Timestamp::now().as_second() + 120)
                        .map_err(|_| HostError::Revoked)?,
                    reference: ContentDigest::of(b"reviewed"),
                    replaces_selection: false,
                    personal_context_on_next_start: true,
                }),
            }),
            steps: None,
            witness: Box::new(Witness(self.current.clone())),
        })
    }
}

#[tokio::test]
async fn setup_requires_selected_enrollment_and_grant_through_final_write() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let owner = member("tablet", "owner", "tenant", 41)?;
    let sibling = member("other", "owner", "tenant", 42)?;
    let (_, instance, grants) = mount(
        &fx.host,
        root.path(),
        &record,
        gate.clone(),
        &[owner.clone(), sibling.clone()],
    )
    .await?;
    let reader = Arc::new(Provider {
        device: owner.device.clone(),
        calls: AtomicUsize::new(0),
        current: Arc::new(AtomicBool::new(true)),
    });
    fx.host
        .install_persistent_uia_presentation(reader.clone())?;
    assert!(!fx.host.persistent_uia_setup_available());
    fx.host.install_persistent_uia_setup(reader.clone())?;
    assert!(fx.host.persistent_uia_setup_available());
    let request = AssistantSetupRequest {
        instance,
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        include_proposal: false,
        include_steps: false,
        recheck: None,
    };
    let phone = persona_revision::observer(&fx.host, &owner, 910, Some(gate.clone())).await?;
    let mut revision = None;
    for insufficient in [
        [Discover, ReadConversation],
        [ReadConversation, SendMessage],
    ] {
        revision = Some(grants.grant(&owner, revision, Timestamp::MAX, &insufficient)?);
        assert!(phone.persistent_uia_setup(request.clone()).await.is_err());
    }
    let required = [Discover, ReadConversation, SendMessage];
    let approved = grants.grant(&owner, revision, Timestamp::MAX, &required)?;
    grants.grant(&sibling, None, Timestamp::MAX, &required)?;
    let other = persona_revision::observer(&fx.host, &sibling, 911, Some(gate.clone())).await?;
    let ungated = persona_revision::observer(&fx.host, &owner, 912, None).await?;
    let steer = visit(&fx.host, &owner, 913, gate).await?;
    for client in [&other, &ungated, &steer] {
        assert!(client.persistent_uia_setup(request.clone()).await.is_err());
    }
    let mut wrong = request.clone();
    wrong.definition.digest = ContentDigest::of(b"another definition");
    assert!(phone.persistent_uia_setup(wrong).await.is_err());
    assert_eq!(reader.calls.load(Ordering::Acquire), 0);
    let (result, guard) = phone.persistent_uia_setup(request.clone()).await?;
    result.validate_for(&request)?;
    let handoff = result.handoff.ok_or("handoff")?;
    assert!(handoff.proposal.is_none());
    // This peer does not know the further checks. The basic ones still arrive.
    assert!(handoff.health.ok_or("health")?.extended.is_none());
    let mut stepped = request.clone();
    stepped.include_steps = true;
    let (known, _) = phone.persistent_uia_setup(stepped.clone()).await?;
    known.validate_for(&stepped)?;
    let health = known.handoff.and_then(|item| item.health).ok_or("health")?;
    assert!(health.extended.is_some());
    let mut sends = 0;
    let mut transmit = || {
        sends += 1;
        Ok(())
    };
    assert!(matches!(
        guard.try_release(&mut transmit),
        Ok(Poll::Ready(()))
    ));
    reader.current.store(false, Ordering::Release);
    assert!(guard.try_release(&mut transmit).is_err());
    reader.current.store(true, Ordering::Release);
    let mut extended = request.clone();
    extended.include_proposal = true;
    let (review, fresh) = phone.persistent_uia_setup(extended.clone()).await?;
    review.validate_for(&extended)?;
    assert!(review.validate_for(&request).is_err());
    let proposal = review
        .handoff
        .and_then(|item| item.proposal)
        .ok_or("proposal")?;
    assert_eq!(review.expires_at, proposal.expires_at());
    grants.grant(
        &owner,
        Some(approved),
        Timestamp::MAX,
        &[Discover, ReadConversation],
    )?;
    assert!(fresh.try_release(&mut transmit).is_err());
    assert_eq!(sends, 1);
    Ok(())
}

impl crate::AssistantWorkbenchProvider for Provider {
    fn execute(
        &self,
        bound: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &harw_protocol::uia::AssistantWorkbenchRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<crate::AssistantWorkbenchProjection, HostError> {
        use harw_protocol::uia::{AssistantWorkbenchAction, AssistantWorkbenchResult};
        if !record.is_active() || !attached() || bound.member().device != self.device {
            return Err(HostError::Revoked);
        }
        let AssistantWorkbenchAction::Save { id, expected, .. } = &request.action else {
            return Err(HostError::Revoked);
        };
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(crate::AssistantWorkbenchProjection {
            sharing_revision: request.sharing_revision.ok_or(HostError::Revoked)?,
            writable: true,
            result: AssistantWorkbenchResult::Saved {
                id: id.clone(),
                revision: expected + 1,
                current_revision: expected + 1,
                replay: false,
                deleted: false,
            },
            witness: Box::new(Witness(self.current.clone())),
        })
    }
}

#[tokio::test]
async fn notebook_requires_a_current_human_grant_and_a_dedicated_edit_visit() -> TestResult {
    use harw_protocol::{
        ClientCaps, SessionPort as _,
        session_wire::HelloParams,
        uia::{AssistantWorkbenchAction, AssistantWorkbenchRequest},
    };
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let owner = member("tablet", "owner", "tenant", 41)?;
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
    assert!(fx.host.persistent_uia_workbench_available());
    let grant_revision = grants.grant(
        &owner,
        None,
        Timestamp::MAX,
        &[Discover, ReadConversation, SendMessage],
    )?;
    let request = AssistantWorkbenchRequest {
        instance,
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        grant_revision,
        sharing_revision: Some(NonZeroU64::MIN),
        action: AssistantWorkbenchAction::Save {
            id: "n".into(),
            expected: 0,
            text: "note".into(),
        },
    };
    let observer = persona_revision::observer(&fx.host, &owner, 921, Some(gate.clone())).await?;
    assert!(
        observer
            .persistent_uia_workbench(request.clone())
            .await
            .is_err()
    );
    let mut client = fx.host.connect(phone_identity(&owner, 922))?;
    client.bind_transport_admission(Arc::new(|| true));
    client.persistent_uia_client = Some(Arc::new(|| true));
    client.bind_persistent_uia_delivery_gate(gate)?;
    let caps = ClientCaps {
        observe: true,
        steer: true,
        ..ClientCaps::NONE
    };
    let hello = client
        .hello(HelloParams {
            client_label: "notebook".to_owned(),
            wire_minor: 1,
            requested_caps: Some(caps),
            features: vec![],
        })
        .await?;
    assert_eq!(hello.granted, caps);
    let phone = Arc::new(client);
    let mut wrong = request.clone();
    wrong.sharing_revision = None;
    assert!(phone.persistent_uia_workbench(wrong).await.is_err());
    let mut stale = request.clone();
    stale.grant_revision = grant_revision.checked_add(1).ok_or("revision")?;
    assert!(phone.persistent_uia_workbench(stale).await.is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let (answer, guard) = phone.persistent_uia_workbench(request.clone()).await?;
    answer.validate_for(&request)?;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    grants.grant(
        &owner,
        Some(grant_revision),
        Timestamp::MAX,
        &[Discover, ReadConversation],
    )?;
    let mut sent = false;
    assert!(
        guard
            .try_release(&mut || {
                sent = true;
                Ok(())
            })
            .is_err()
    );
    assert!(!sent);
    assert!(phone.persistent_uia_workbench(request).await.is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    Ok(())
}
