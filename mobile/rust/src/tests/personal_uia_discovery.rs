//! Exercise the public mobile picker and visit APIs over the verified Client Onion route.
use std::num::NonZeroU64;
use std::sync::Mutex;

use harw_node_listener::{IdentityMapper, ListenerError, MapFuture};
use harw_node_transport::{AuthenticatedPeer, node_key_fingerprint};
use harw_protocol::uia::{
    AssistantAvailability, AssistantCapability, AssistantInstanceId, AssistantInstanceKey,
    AssistantInstanceRef, AssistantPresentationSnapshot, AssistantScope,
    AssistantWorkDriverStatusRequest, CoordinatorRef, DefinitionRef,
};
use harw_session_host::{
    AssistantDeviceGrant, AssistantGrantAuthority, AssistantPresentationProvider, AssistantTrust,
    ClientIdentity, ConnectionId,
    membership::{UserMembershipResolver, VerifiedUserMembership},
};
use harw_types::ContentDigest;

use super::*;

const SHARED_NAME: &str = "Assistant";

struct Selected {
    // Removing the grant leaves the instance mounted.
    granted_name: Mutex<Option<&'static str>>,
    denied: AtomicUsize,
}

struct Directory {
    registry: RegistryIdentityMapper,
    member: VerifiedUserMembership,
    first: AssistantInstanceRef,
    second: AssistantInstanceRef,
    selected: Arc<Selected>,
}

fn fingerprint(enrollment: &DeviceEnrollment) -> TestResult<[u8; 32]> {
    node_key_fingerprint(&hex::decode(&enrollment.public_key_hex)?)
        .ok_or_else(|| "invalid fixture public key".into())
}

fn mount(
    registry: RegistryIdentityMapper,
    host: &SessionHost,
    phone: &DeviceEnrollment,
    server: &DeviceEnrollment,
    selected: Arc<Selected>,
) -> TestResult<Arc<Directory>> {
    let member = VerifiedUserMembership {
        user_id: "fixture-owner".into(),
        tenant: TenantId::try_from_str("test-tenant")?,
        device: DeviceId::try_from_str("phone-device")?,
        node: NodeId::try_from_str(phone.node_id.as_str())?,
        key_fingerprint: fingerprint(phone)?,
        issued_revision: 1,
    };
    let node = NodeId::try_from_str(server.node_id.as_str())?;
    let key = fingerprint(server)?;
    let trust = AssistantTrust {
        issuer: node.clone(),
        issuer_key_fingerprint: key,
        coordinator: node.clone(),
        coordinator_key_fingerprint: key,
    };
    let first = AssistantInstanceRef {
        key: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: node.clone(),
                issuer_key_fingerprint: key,
                tenant: member.tenant.clone(),
                user_id: member.user_id.clone(),
            },
            instance_id: AssistantInstanceId::parse("alpha")?,
        },
        coordinator: CoordinatorRef {
            node,
            key_fingerprint: key,
            epoch: NonZeroU64::new(host.epoch()).ok_or("missing host epoch")?,
        },
    };
    let mut second = first.clone();
    second.key.instance_id = AssistantInstanceId::parse("beta")?;
    let directory = Arc::new(Directory {
        registry,
        member,
        first,
        second,
        selected,
    });
    host.install_user_memberships(directory.clone())?;
    host.install_persistent_uia_admission(trust, directory.clone())?;
    host.install_persistent_uia_presentation(directory.clone())?;
    assert!(host.persistent_uia_discovery_available());
    Ok(directory)
}

// The listener independently matches this enrollment pin to the authenticated
// transport witness on every Assistant connection.
impl IdentityMapper for Directory {
    fn map(&self, peer: &AuthenticatedPeer, connection: ConnectionId) -> MapFuture<'_> {
        let mapped = self.registry.map(peer, connection);
        Box::pin(async move {
            let mut identity = mapped.await?;
            if identity.authenticated_node.as_ref() != Some(&self.member.node)
                || identity.device.as_ref() != Some(&self.member.device)
                || identity.tenant.as_ref() != Some(&self.member.tenant)
            {
                return Err(ListenerError::UnknownPeer);
            }
            identity.authenticated_key_fingerprint = Some(self.member.key_fingerprint);
            Ok(identity)
        })
    }
}

impl UserMembershipResolver for Directory {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, HostError> {
        let current = self.registry.enrolled_human_identity(identity)
            && identity.authenticated_node.as_ref() == Some(&self.member.node)
            && identity.authenticated_key_fingerprint == Some(self.member.key_fingerprint)
            && identity.device.as_ref() == Some(&self.member.device)
            && identity.tenant.as_ref() == Some(&self.member.tenant);
        Ok(current.then(|| self.member.clone()))
    }
}

impl Directory {
    fn name(&self, instance: &AssistantInstanceRef) -> Result<Option<&'static str>, HostError> {
        if instance == &self.first {
            return Ok(Some(SHARED_NAME));
        }
        if instance != &self.second {
            return Ok(None);
        }
        self.selected
            .granted_name
            .lock()
            .map(|name| *name)
            .map_err(|_| HostError::Revoked)
    }
}

impl AssistantGrantAuthority for Directory {
    fn mounted_instances(&self) -> Option<Vec<AssistantInstanceRef>> {
        Some(vec![self.second.clone(), self.first.clone()])
    }

    fn current_grant(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        if member != &self.member {
            return Ok(None);
        }
        if self.name(instance)?.is_none() {
            if instance == &self.second {
                self.selected.denied.fetch_add(1, Ordering::SeqCst);
            }
            return Ok(None);
        }
        Ok(Some(AssistantDeviceGrant {
            settings_scope: None,
            lifecycle_scope: None,
            instance: instance.clone(),
            member: member.clone(),
            revision: NonZeroU64::MIN,
            expires_at: jiff::Timestamp::MAX,
            capabilities: vec![AssistantCapability::Discover],
        }))
    }
}

impl AssistantPresentationProvider for Directory {
    fn read_presentation(
        &self,
        instance: &AssistantInstanceRef,
        viewer: &VerifiedUserMembership,
        include_unread: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        if viewer != &self.member || include_unread {
            return Err(HostError::Revoked);
        }
        let Some(name) = self.name(instance)? else {
            return Ok(None);
        };
        Ok(Some(AssistantPresentationSnapshot {
            instance: instance.clone(),
            display_name: name.into(),
            description: None,
            avatar: None,
            definition: DefinitionRef {
                id: "fixture".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(instance.key.instance_id.as_str().as_bytes()),
            },
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![AssistantCapability::Discover],
            unread_count: None,
        }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor and creates an ephemeral Onion test service"]
async fn live_onion_mobile_discovers_selects_and_reopens_a_personal_uia_without_import()
-> TestResult {
    let selected = Arc::new(Selected {
        granted_name: Mutex::new(Some(SHARED_NAME)),
        denied: AtomicUsize::new(0),
    });
    let mut target = None;
    let fixture = HostFixture::start_with_mapper(false, |registry, host, phone, server| {
        let directory = mount(registry, host, phone, server, selected.clone())?;
        target = Some(directory.second.clone());
        Ok(directory)
    })
    .await?;
    // The host checks access independently of this selector. This fixture
    // serves presentation only, so assertions stop at that admission boundary.
    let work = AssistantWorkDriverStatusRequest {
        version: AssistantWorkDriverStatusRequest::VERSION,
        instance: target.ok_or("missing mounted instance")?,
        config_revision: NonZeroU64::MIN,
        work_id: WorkId::try_from_str("fixture-work")?,
        admission: ContentDigest::of(b"fixture-work-selector"),
    };
    with_live_onion(&fixture, async |profile, _| {
        let core = &fixture.core;
        let choices = core.discover_personal_uias(profile.clone()).await?;
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().all(|choice| {
            choice.display_name == SHARED_NAME
                && choice.availability == MobilePersonalUiaAvailability::Available
        }));
        assert!(choices.iter().any(|choice| choice.instance_id == "alpha"));
        let choice = choices
            .iter()
            .find(|choice| choice.instance_id == "beta")
            .ok_or("missing second instance")?;

        // A directory entry cannot be saved or used as an already reviewed visit.
        assert!(matches!(
            core.encode_personal_uia_recovery(profile.clone(), choice.selection.clone(), None),
            Err(MobileError::Denied { .. })
        ));
        assert!(matches!(
            core.reopen_personal_uia_visit(profile.clone(), choice.selection.clone())
                .await,
            Err(MobileError::Denied { .. })
        ));
        *selected.granted_name.lock().unwrap() = Some("Selected assistant");
        let visit = core
            .open_discovered_personal_uia_visit(profile.clone(), choice.selection.clone())
            .await?;
        assert_eq!(
            visit.presentation().ok_or("missing visit")?.display_name,
            "Selected assistant"
        );
        let saved = visit.selection().ok_or("missing verified selection")?;
        assert!(saved.same_reference(choice.selection.clone()));
        let recovery = core.encode_personal_uia_recovery(profile.clone(), saved.clone(), None)?;
        assert!(!recovery.is_empty());

        // A presentation-only peer cannot supply a revision. The rejected
        // read must leave the selected visit available for other operations.
        assert!(matches!(
            visit.persona_revision().await,
            Err(MobileError::Denied { .. })
        ));
        assert_eq!(
            visit.presentation().ok_or("lost visit")?.display_name,
            "Selected assistant"
        );
        assert!(
            visit
                .selection()
                .ok_or("lost selection")?
                .same_reference(saved.clone())
        );

        let document = work.encode_document()?;
        let activity = visit.import_activity(document.clone())?;
        let mut wrong = work.clone();
        wrong.instance.key.instance_id = AssistantInstanceId::parse("alpha")?;
        assert!(matches!(
            visit.import_activity(wrong.encode_document()?),
            Err(MobileError::Denied { .. })
        ));

        // Reconnecting to the very same profile invalidates the picker, even
        // while the prior visit keeps a strong reference to its original link.
        core.reconnect()?;
        assert!(visit.presentation().is_none());
        assert!(visit.selection().is_none());
        assert!(matches!(
            visit.persona_revision().await,
            Err(MobileError::Disconnected)
        ));
        assert!(matches!(
            visit.read_activity(activity.clone()).await,
            Err(MobileError::Disconnected)
        ));
        assert!(matches!(
            visit.import_activity(document.clone()),
            Err(MobileError::Disconnected)
        ));
        assert!(matches!(
            core.open_discovered_personal_uia_visit(profile.clone(), choice.selection.clone())
                .await,
            Err(MobileError::Disconnected)
        ));
        *selected.granted_name.lock().unwrap() = Some("Renamed assistant");
        let reopened = core
            .reopen_personal_uia_visit(profile.clone(), saved.clone())
            .await?;
        assert_eq!(
            reopened
                .presentation()
                .ok_or("missing reopened visit")?
                .display_name,
            "Renamed assistant"
        );
        assert!(
            reopened
                .selection()
                .ok_or("missing selection")?
                .same_reference(saved.clone())
        );

        // The same reviewed selection and document work on the fresh activity lane.
        let activity_visit = core
            .reopen_personal_uia_activity_visit(profile.clone(), saved.clone())
            .await?;
        let imported = activity_visit.import_activity(document)?;
        activity_visit.retire();
        assert!(matches!(
            activity_visit.read_activity(imported).await,
            Err(MobileError::Disconnected)
        ));

        // Only withdraw the exact instance grant. Each attempt must reach the
        // host admission check independently, before any job status lookup.
        *selected.granted_name.lock().unwrap() = None;
        let before = selected.denied.load(Ordering::SeqCst);
        assert!(matches!(
            core.reopen_personal_uia_activity_visit(profile.clone(), saved.clone())
                .await,
            Err(MobileError::Denied { .. })
        ));
        let after_reopen = selected.denied.load(Ordering::SeqCst);
        assert!(after_reopen > before);
        assert!(matches!(
            core.refresh_personal_uia_activity(profile.clone(), activity)
                .await,
            Err(MobileError::Denied { .. })
        ));
        let after_refresh = selected.denied.load(Ordering::SeqCst);
        assert!(after_refresh > after_reopen);
        assert!(matches!(
            core.reopen_personal_uia_visit(profile.clone(), saved).await,
            Err(MobileError::Denied { .. })
        ));
        assert!(selected.denied.load(Ordering::SeqCst) > after_refresh);
        let visible = core.discover_personal_uias(profile).await?;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].instance_id, "alpha");
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}
