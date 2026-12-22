//! The personal conversation for one OS user on the server itself. The
//! listener takes the user ID from the kernel, the mounted policy decides
//! whether this user is the owner now. Off is the default. A local connection
//! never gets the rights of an enrolled device.

use std::sync::Arc;

use harw_protocol::{ClientCaps, SessionPort as _, session_wire::HelloParams};
use harw_types::{
    ApprovalActor, AuthStrength, IngressSurface, PermissionTier, Principal, PrincipalKind,
    TrustZone,
};

use super::{AssistantCapability, AssistantSendGate, HostConnection, SessionHost, unavailable};
use crate::{
    ClientIdentity, ConnectionId, HostError,
    listeners::{LOCAL_OWNER_DEVICE_PREFIX, LocalOwnerAuthority, LocalOwnerProof},
};

const LOCAL_CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};
const LABEL: &str = "local-device";

/// Everything a local connection can ever do. A new capability is refused
/// until it is added here on purpose.
pub(super) fn permits(caps: ClientCaps, capability: AssistantCapability) -> bool {
    match capability {
        AssistantCapability::Discover | AssistantCapability::ReadConversation => caps.observe,
        AssistantCapability::SendMessage => caps.observe && caps.steer,
        _ => false,
    }
}

fn principal_id(uid: u32) -> String {
    format!("uid:{uid}")
}

async fn current(
    authority: Arc<dyn LocalOwnerAuthority>,
) -> Result<Option<LocalOwnerProof>, HostError> {
    tokio::task::spawn_blocking(move || authority.current())
        .await
        .map_err(|_| HostError::Storage("local owner lookup stopped".into()))?
}

impl SessionHost {
    /// Mount the reader of the local access policy. This opens no socket and
    /// admits nobody while the policy is off.
    ///
    /// # Errors
    /// Refused while draining, without the persistent UIA admission, and for
    /// a second reader.
    pub fn install_persistent_uia_local(
        &self,
        authority: Arc<dyn LocalOwnerAuthority>,
    ) -> Result<(), HostError> {
        if self.is_draining() {
            return Err(unavailable());
        }
        self.inner
            .persistent_uia
            .get()
            .ok_or_else(unavailable)?
            .local
            .set(authority)
            .map_err(|_| unavailable())
    }

    /// Admit the owner on this server. `peer_uid` comes from the kernel
    /// (`SO_PEERCRED`), never from a frame. `live` ends the connection, and
    /// `gate` orders every send and every reply with the device policy.
    ///
    /// # Errors
    /// `Denied` while local access is off or belongs to another user. An
    /// unreadable policy keeps its own error.
    pub async fn connect_persistent_uia_local(
        &self,
        peer_uid: u32,
        live: Arc<dyn Fn() -> bool + Send + Sync>,
        gate: AssistantSendGate,
    ) -> Result<Arc<HostConnection>, HostError> {
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        let policy = authority.local.get().cloned().ok_or_else(unavailable)?;
        let proof = current(policy).await?.ok_or_else(unavailable)?;
        let member = &proof.member;
        let scope = &proof.instance.scope;
        if proof.uid != peer_uid
            || member.tenant != scope.tenant
            || member.user_id != scope.user_id
            || scope.issuer != authority.issuer
            || scope.issuer_key_fingerprint != authority.issuer_key_fingerprint
            || member.node != authority.coordinator.node
            || !member
                .device
                .as_str()
                .starts_with(LOCAL_OWNER_DEVICE_PREFIX)
            || member.key_fingerprint == [0; 32]
            || member.issued_revision == 0
            || authority.presentation.get().is_none()
            || authority.writer.get().is_none()
            || !self.admits_owner_epoch(authority.coordinator.epoch)
            || !live()
        {
            return Err(unavailable());
        }
        let id = principal_id(peer_uid);
        let mut connection = self.connect(ClientIdentity {
            principal: Principal::trusted_ingress(
                PrincipalKind::Human,
                id.clone(),
                IngressSurface::Cli,
                PermissionTier::Operator,
            ),
            tenant: Some(member.tenant.clone()),
            caps: LOCAL_CAPS,
            device: Some(member.device.clone()),
            authenticated_node: Some(member.node.clone()),
            authenticated_key_fingerprint: Some(member.key_fingerprint),
            actor: ApprovalActor::Operator { id },
            label: LABEL.into(),
            zone: TrustZone::Local,
            strength: AuthStrength::PeerCredential,
            connection: ConnectionId::next(),
            agent: None,
        })?;
        // Both gates are only accepted before the hello.
        connection.bind_transport_admission(Arc::clone(&live));
        connection.persistent_uia_client = Some(live);
        connection.bind_persistent_uia_delivery_gate(Arc::clone(&gate))?;
        connection.bind_persistent_uia_send_gate(gate)?;
        connection
            .hello(HelloParams {
                client_label: LABEL.into(),
                wire_minor: 1,
                features: Vec::new(),
                requested_caps: Some(LOCAL_CAPS),
            })
            .await
            .map_err(|_| unavailable())?;
        Ok(Arc::new(connection))
    }
}

impl HostConnection {
    /// The exact shape [`SessionHost::connect_persistent_uia_local`] builds.
    /// Another local or remote connection never has it.
    pub(super) fn is_local_owner(&self) -> bool {
        let identity = &self.identity;
        self.ordinary_presence
            && identity.zone == TrustZone::Local
            && identity.strength == AuthStrength::PeerCredential
            && identity.principal.kind() == PrincipalKind::Human
            && identity.principal.surface() == IngressSurface::Cli
            && identity.principal.tier() == PermissionTier::Operator
            && identity.agent.is_none()
            && !identity.caps.approve
            && identity.tenant.is_some()
            && identity.authenticated_node.is_some()
            && identity
                .device
                .as_ref()
                .is_some_and(|device| device.as_str().starts_with(LOCAL_OWNER_DEVICE_PREFIX))
            && identity
                .principal
                .id()
                .strip_prefix("uid:")
                .is_some_and(|uid| uid.parse::<u32>().is_ok())
            && identity
                .authenticated_key_fingerprint
                .is_some_and(|pin| pin != [0; 32])
    }

    /// The current policy for exactly this local connection. `None` for every
    /// other connection, which has to prove its device membership instead. A
    /// policy which is off or changed meanwhile revokes the connection.
    pub(super) async fn local_owner_proof(&self) -> Result<Option<LocalOwnerProof>, HostError> {
        if !self.is_local_owner() {
            return Ok(None);
        }
        if !self.granted()?.observe {
            return Err(unavailable());
        }
        let policy = self
            .host
            .persistent_uia
            .get()
            .and_then(|authority| authority.local.get())
            .cloned()
            .ok_or_else(unavailable)?;
        let proof = current(policy).await?.ok_or(HostError::Revoked)?;
        if self.identity.principal.id() != principal_id(proof.uid)
            || !proof.member.matches(&self.identity)
        {
            return Err(HostError::Revoked);
        }
        self.granted()?;
        Ok(Some(proof))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
        CoordinatorRef,
    };
    use harw_session_store::TranscriptStore;
    use harw_types::{DeviceId, NodeId, SessionId, TenantId};
    use jiff::Timestamp;

    use super::*;
    use crate::{
        AssistantDeviceGrant, AssistantGrantAuthority, AssistantPresentationProvider,
        AssistantTrust, HostConfig,
        approvals::MemoryApprovals,
        driver::{
            CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome,
        },
        identity::test_identity::scoped,
        membership::{UserMembershipResolver, VerifiedUserMembership},
        replay::MemoryTranscripts,
        uia_catalog::PersonalUiaCatalog,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const UID: u32 = 841;

    struct NoTurns;

    fn no_turns<T: Send + 'static>() -> DriverFuture<'static, T> {
        Box::pin(async { Err(HostError::NotImplemented("test turn")) })
    }

    impl TurnDriver for NoTurns {
        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            no_turns()
        }

        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            no_turns()
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            no_turns()
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            no_turns()
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    /// Grants every member everything, so only the host rules can refuse.
    struct Authority {
        policy: Mutex<Option<LocalOwnerProof>>,
        broken: AtomicBool,
    }

    impl LocalOwnerAuthority for Authority {
        fn current(&self) -> Result<Option<LocalOwnerProof>, HostError> {
            if self.broken.load(Ordering::Acquire) {
                return Err(HostError::Storage("unreadable".into()));
            }
            self.policy
                .lock()
                .map(|policy| policy.clone())
                .map_err(|_| HostError::Revoked)
        }
    }

    impl UserMembershipResolver for Authority {
        fn resolve_current(
            &self,
            identity: &ClientIdentity,
        ) -> Result<Option<VerifiedUserMembership>, HostError> {
            // Would answer for the local member too, if the host asked.
            let phone = phone()?;
            let local = self.current()?.map(|proof| proof.member);
            Ok([Some(phone), local]
                .into_iter()
                .flatten()
                .find(|member| member.matches(identity)))
        }
    }

    impl AssistantGrantAuthority for Authority {
        fn current_grant(
            &self,
            instance: &AssistantInstanceRef,
            member: &VerifiedUserMembership,
        ) -> Result<Option<AssistantDeviceGrant>, HostError> {
            Ok(Some(AssistantDeviceGrant {
                instance: instance.clone(),
                member: member.clone(),
                revision: NonZeroU64::MIN,
                expires_at: Timestamp::MAX,
                capabilities: vec![
                    AssistantCapability::Discover,
                    AssistantCapability::ReadConversation,
                    AssistantCapability::SendMessage,
                    AssistantCapability::ObserveActivity,
                    AssistantCapability::ReadPersonaRevision,
                ],
                settings_scope: None,
                lifecycle_scope: None,
            }))
        }
    }

    struct NoPresentation;

    impl AssistantPresentationProvider for NoPresentation {
        fn read_presentation(
            &self,
            _: &AssistantInstanceRef,
            _: &VerifiedUserMembership,
            _: bool,
        ) -> Result<Option<harw_protocol::uia::AssistantPresentationSnapshot>, HostError> {
            Ok(None)
        }
    }

    fn id<T>(value: Result<T, harw_types::InvalidId>) -> Result<T, HostError> {
        value.map_err(|_| HostError::Revoked)
    }

    fn phone() -> Result<VerifiedUserMembership, HostError> {
        Ok(VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: id(TenantId::try_from_str("tenant"))?,
            device: id(DeviceId::try_from_str("phone"))?,
            node: id(NodeId::try_from_str("phone-node"))?,
            key_fingerprint: [17; 32],
            issued_revision: 3,
        })
    }

    fn proof() -> TestResult<LocalOwnerProof> {
        let phone = phone()?;
        Ok(LocalOwnerProof {
            uid: UID,
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [23; 32],
                    tenant: phone.tenant.clone(),
                    user_id: phone.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse("uia-local")?,
            },
            member: VerifiedUserMembership {
                device: DeviceId::try_from_str("local-owner-0123456789abcdef")?,
                node: NodeId::try_from_str("coordinator")?,
                key_fingerprint: [31; 32],
                ..phone
            },
        })
    }

    struct Fixture {
        _root: tempfile::TempDir,
        host: SessionHost,
        authority: Arc<Authority>,
    }

    impl Fixture {
        fn open(policy: Option<LocalOwnerProof>) -> TestResult<Self> {
            use std::os::unix::fs::DirBuilderExt as _;

            let root = tempfile::tempdir()?;
            let path = |name: &str| root.path().join(name);
            for name in ["state", "catalog", "transcript"] {
                std::fs::DirBuilder::new().mode(0o700).create(path(name))?;
            }
            let host = SessionHost::open(
                HostConfig::new(path("state")),
                Arc::new(NoTurns),
                Arc::new(MemoryTranscripts::new()),
                Arc::new(MemoryApprovals::new()),
            )?;
            let authority = Arc::new(Authority {
                policy: Mutex::new(policy),
                broken: AtomicBool::new(false),
            });
            let scope = proof()?.instance.scope;
            host.install_user_memberships(authority.clone())?;
            assert!(host.install_persistent_uia_local(authority.clone()).is_err());
            host.install_persistent_uia_admission(
                AssistantTrust {
                    issuer: scope.issuer,
                    issuer_key_fingerprint: scope.issuer_key_fingerprint,
                    coordinator: NodeId::try_from_str("coordinator")?,
                    coordinator_key_fingerprint: [29; 32],
                },
                authority.clone(),
            )?;
            host.install_persistent_uia_writer(
                Arc::new(PersonalUiaCatalog::open(&path("catalog"))?),
                Arc::new(TranscriptStore::new(&path("transcript"))),
            )?;
            host.install_persistent_uia_presentation(Arc::new(NoPresentation))?;
            host.install_persistent_uia_local(authority.clone())?;
            assert!(host.install_persistent_uia_local(authority.clone()).is_err());
            Ok(Self {
                _root: root,
                host,
                authority,
            })
        }

        async fn connect(&self, uid: u32) -> Result<Arc<HostConnection>, HostError> {
            self.host
                .connect_persistent_uia_local(
                    uid,
                    Arc::new(|| true),
                    Arc::new(|effect: &mut dyn FnMut() -> Result<(), HostError>| effect()),
                )
                .await
        }

        fn set(&self, policy: Option<LocalOwnerProof>) -> TestResult {
            *self.authority.policy.lock().map_err(|_| "policy lock")? = policy;
            Ok(())
        }
    }

    async fn admits(
        client: &HostConnection,
        capability: AssistantCapability,
    ) -> TestResult<Result<(), HostError>> {
        Ok(client
            .admit_persistent_uia(AssistantInstanceId::parse("uia-local")?, capability)
            .await
            .map(|_| ()))
    }

    #[test]
    fn only_the_three_conversation_rights_exist_locally() {
        for capability in [
            AssistantCapability::ObserveActivity,
            AssistantCapability::ReadPersonaRevision,
            AssistantCapability::DelegateTasks,
            AssistantCapability::Configure,
            AssistantCapability::ManageLifecycle,
        ] {
            assert!(!permits(LOCAL_CAPS, capability));
            assert!(!permits(ClientCaps::ALL, capability));
        }
        assert!(permits(LOCAL_CAPS, AssistantCapability::SendMessage));
        assert!(!permits(
            ClientCaps::OBSERVE,
            AssistantCapability::SendMessage
        ));
        assert!(!permits(ClientCaps::NONE, AssistantCapability::Discover));
    }

    #[tokio::test]
    async fn the_owner_gets_exactly_the_conversation_and_no_device_membership() -> TestResult {
        let fixture = Fixture::open(Some(proof()?))?;
        let client = fixture.connect(UID).await?;
        assert!(client.is_local_owner() && !client.is_persistent_uia_device());
        for capability in [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ] {
            admits(&client, capability).await??;
        }
        for capability in [
            AssistantCapability::ObserveActivity,
            AssistantCapability::ReadPersonaRevision,
            AssistantCapability::Configure,
            AssistantCapability::ManageLifecycle,
            AssistantCapability::DelegateTasks,
        ] {
            assert!(admits(&client, capability).await?.is_err());
        }
        // The resolver would answer. The host must not ask it for this origin.
        assert!(client.authenticated_membership().await.is_err());
        let other = AssistantInstanceId::parse("uia-other")?;
        assert!(matches!(
            client
                .admit_persistent_uia(other, AssistantCapability::Discover)
                .await,
            Err(HostError::NotFound)
        ));
        assert!(matches!(
            client
                .admit_personal_read(
                    proof()?.instance.instance_id,
                    AssistantCapability::ReadConversation,
                    true,
                )
                .await,
            Err(HostError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn off_another_user_and_foreign_facts_are_refused() -> TestResult {
        let fixture = Fixture::open(None)?;
        assert!(matches!(
            fixture.connect(UID).await,
            Err(HostError::Denied(_))
        ));
        fixture.set(Some(proof()?))?;
        for uid in [0, UID + 1] {
            assert!(fixture.connect(uid).await.is_err());
        }
        let changes: [fn(&mut LocalOwnerProof) -> TestResult; 6] = [
            |proof| {
                proof.member.device = DeviceId::try_from_str("phone")?;
                Ok(())
            },
            |proof| {
                proof.member.node = NodeId::try_from_str("phone-node")?;
                Ok(())
            },
            |proof| {
                proof.member.key_fingerprint = [0; 32];
                Ok(())
            },
            |proof| {
                proof.member.issued_revision = 0;
                Ok(())
            },
            |proof| {
                proof.member.user_id = "someone".into();
                Ok(())
            },
            |proof| {
                proof.instance.scope.issuer_key_fingerprint = [24; 32];
                Ok(())
            },
        ];
        for change in changes {
            let mut changed = proof()?;
            change(&mut changed)?;
            fixture.set(Some(changed))?;
            assert!(fixture.connect(UID).await.is_err());
        }
        fixture.authority.broken.store(true, Ordering::Release);
        assert!(matches!(
            fixture.connect(UID).await,
            Err(HostError::Storage(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_policy_ends_the_rights_of_an_open_connection() -> TestResult {
        let fixture = Fixture::open(Some(proof()?))?;
        let client = fixture.connect(UID).await?;
        let read = AssistantCapability::ReadConversation;
        admits(&client, read).await??;
        let mut other = proof()?;
        other.member.key_fingerprint = [32; 32];
        let mut user = proof()?;
        user.uid += 1;
        for policy in [None, Some(other), Some(user)] {
            fixture.set(policy)?;
            assert!(matches!(
                admits(&client, read).await?,
                Err(HostError::Revoked)
            ));
        }
        // Unreadable stays distinct from revoked.
        fixture.authority.broken.store(true, Ordering::Release);
        assert!(matches!(
            admits(&client, read).await?,
            Err(HostError::Storage(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_remote_device_keeps_its_own_rules() -> TestResult {
        let fixture = Fixture::open(Some(proof()?))?;
        let member = phone()?;
        let mut identity = scoped(UID, PermissionTier::Operator, &member.tenant);
        // The same local user without the policy path gets nothing.
        let plain = fixture.host.connect(identity.clone())?;
        assert!(!plain.is_local_owner());
        identity.connection = ConnectionId::next();
        identity.principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("device:{}", member.device),
            IngressSurface::Gateway,
            PermissionTier::Operator,
        );
        identity.zone = TrustZone::Remote;
        identity.strength = AuthStrength::MutualTls;
        identity.device = Some(member.device.clone());
        identity.authenticated_node = Some(member.node.clone());
        identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
        let mut client = fixture.host.connect(identity)?;
        client.bind_transport_admission(Arc::new(|| true));
        client.persistent_uia_client = Some(Arc::new(|| true));
        client
            .hello(HelloParams {
                client_label: "test".into(),
                wire_minor: 1,
                features: Vec::new(),
                requested_caps: Some(ClientCaps::OBSERVE),
            })
            .await?;
        assert!(client.is_persistent_uia_device() && !client.is_local_owner());
        assert!(client.local_owner_proof().await?.is_none());
        admits(&client, AssistantCapability::ReadPersonaRevision)
            .await?
            .expect_err("no persona reader is mounted");
        admits(&client, AssistantCapability::ReadConversation).await??;
        assert!(
            admits(&client, AssistantCapability::SendMessage)
                .await?
                .is_err()
        );
        // Turning local access off does not touch the phone.
        fixture.set(None)?;
        admits(&client, AssistantCapability::ReadConversation).await??;
        let coordinator = CoordinatorRef {
            node: NodeId::try_from_str("coordinator")?,
            key_fingerprint: [29; 32],
            epoch: NonZeroU64::new(fixture.host.epoch()).ok_or("epoch")?,
        };
        let admission = client
            .admit_persistent_uia(
                AssistantInstanceId::parse("uia-local")?,
                AssistantCapability::Discover,
            )
            .await?;
        assert!(admission.instance().coordinator == coordinator);
        assert!(admission.member() == &member);
        Ok(())
    }
}
