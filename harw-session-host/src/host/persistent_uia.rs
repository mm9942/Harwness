//! Point-in-time admission for a separately mounted persistent UIA authority.

use std::{
    num::NonZeroU64,
    sync::{Arc, OnceLock},
};

mod discovery;
mod local;
mod writer;
pub use writer::{
    AssistantApprovalsProvider, AssistantAutomationProvider, AssistantCapabilitiesProvider,
    AssistantChatSettingsProvider, AssistantContactProvider, AssistantCooperationProvider,
    AssistantDefenseProvider, AssistantDevicesProvider, AssistantIntentsProvider,
    AssistantLearningControlProvider, AssistantNotebook2Provider, AssistantNoticesProvider,
    AssistantPersonaEditorProvider, AssistantPolicyProvider, AssistantProjectProvider,
    AssistantProvisioningProvider, AssistantResultDecisionProvider,
    AssistantSessionControlProvider, AssistantThreadsProvider, AssistantTopicsProvider,
    AssistantWatchesProvider, AssistantWorkControlProvider, AssistantWorkListProvider,
    PersistentUiaReviewTargets,
};
pub use writer::{
    AssistantAttachmentCapabilityProvider, AssistantAttachmentPutProvider,
    AssistantAttachmentReadProvider, AssistantAttachmentRefused, AssistantAttachmentStore,
    AssistantAttachmentVault, AssistantConversationVisit, AssistantDocumentText,
    AssistantHistoryV2Details, AssistantHistoryV2Provider, AssistantHistoryV2Query,
    AssistantHistoryV2Read, AssistantStoredFiles, AssistantSubmitV2Provider, AssistantTurnFiles,
    AssistantTurnLiveProvider,
};
pub use writer::{
    AssistantDeliveryGuard, AssistantDeliveryScope, AssistantHistoryCursor,
    AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryPartCursor,
    AssistantHistoryPartPage, AssistantHistoryRequest, AssistantHistoryRole,
    AssistantInboxDeliveryGuard, AssistantInteractionCheck, AssistantInteractionHorizon,
    AssistantInteractionReceipt, AssistantLearningProvider, AssistantMemoryProvider,
    AssistantNotebookDeliveryGuard, AssistantNotebookWitness, AssistantOutreachProvider,
    AssistantPlanningProvider, AssistantSchedulingProvider, AssistantSendGate,
    AssistantSetupProjection, AssistantSetupProvider, AssistantSetupStepsSource,
    AssistantSubmitHorizon, AssistantSubmitStatus, AssistantTurnTarget, AssistantTurnWriter,
    AssistantWorkbenchProjection, AssistantWorkbenchProvider, MAX_ASSISTANT_HISTORY_MESSAGES,
    canonical_persistent_uia_user_message_id,
};
pub use writer::{
    AssistantJobStatusProvider, AssistantWorkDriverOrigin, AssistantWorkDriverStatusProvider,
};
pub use writer::{
    CompletedPersonalUiaReceipt, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
};

use harw_protocol::{
    ClientCaps,
    uia::{
        AssistantCapability, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
        AssistantOwnerWorkReference, AssistantPersonaRevisionReply,
        AssistantPersonaRevisionRequest, AssistantPresentationSnapshot, AssistantScope,
        CoordinatorRef,
    },
};
use harw_types::{AuthStrength, IngressSurface, NodeId, PrincipalKind, TrustZone};
use jiff::Timestamp;

use super::{HostConnection, SessionHost};
use crate::{
    ConnectionId, HostError, listeners::LocalOwnerAuthority, membership::VerifiedUserMembership,
};

/// Pins from explicit local composition. The issuer is the authority behind
/// the mounted membership resolver. The coordinator is this host.
pub struct AssistantTrust {
    pub issuer: NodeId,
    pub issuer_key_fingerprint: [u8; 32],
    pub coordinator: NodeId,
    pub coordinator_key_fingerprint: [u8; 32],
}

/// A current explicit owner grant from the configured coordinator's store.
/// Membership in the owner account alone grants no persistent UIA access.
pub struct AssistantDeviceGrant {
    pub instance: AssistantInstanceRef,
    pub member: VerifiedUserMembership,
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
    pub capabilities: Vec<AssistantCapability>,
    /// Immutable digest of the local device settings review, if granted.
    pub settings_scope: Option<harw_types::ContentDigest>,
    /// Independent local pause/resume review bound to the exact coordinator.
    pub lifecycle_scope: Option<harw_types::ContentDigest>,
}

impl AssistantDeviceGrant {
    fn permits(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        capability: AssistantCapability,
        now: Timestamp,
    ) -> bool {
        &self.instance == instance
            && &self.member == member
            && now < self.expires_at
            && self.capabilities.contains(&capability)
            && match capability {
                AssistantCapability::DelegateTasks => {
                    crate::uia_grants::permits_personal_cycle(&self.capabilities)
                }
                AssistantCapability::ManageLifecycle => {
                    self.lifecycle_scope.is_some()
                        && crate::uia_grants::permits_lifecycle(&self.capabilities)
                }
                AssistantCapability::Configure => {
                    self.settings_scope.is_some()
                        && crate::uia_grants::permits_settings(&self.capabilities)
                }
                AssistantCapability::ReadPersonaRevision => {
                    crate::uia_grants::permits_persona_revision(&self.capabilities)
                }
                _ => true,
            }
    }
}

/// Trusted reader for the explicitly selected coordinator and membership
/// issuer. Implementations resolve a live owner/device grant from their
/// authoritative store. A missing, revoked or ambiguous row returns no grant.
pub trait AssistantGrantAuthority: Send + Sync {
    /// Opt in to discovery with the fixed in-memory directory mounted at
    /// startup. This must not perform I/O. Entries are candidates only.
    /// The host checks scope and an exact live device grant for each one.
    fn mounted_instances(&self) -> Option<Vec<AssistantInstanceRef>> {
        None
    }

    fn current_grant(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError>;

    /// Hold current membership and device grant policy through one write.
    /// Implementations must verify the exact binding, SendMessage and
    /// ReadConversation capabilities, revision and expiry under the same
    /// guards used by policy mutation. The composer reads personal history.
    /// A snapshot or a policy backend without a held guard cannot write.
    fn with_current_send(
        &self,
        _instance: &AssistantInstanceRef,
        _member: &VerifiedUserMembership,
        _revision: NonZeroU64,
        _expires_at: Timestamp,
        _commit: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        Err(HostError::Revoked)
    }

    /// Hold current membership and the exact device grant while admitting a
    /// short outbound transport poll. History requires ReadConversation.
    /// Confirmation also requires SendMessage. Activity uses its independent
    /// ObserveActivity grant. Persona revision needs both Discover and
    /// ReadPersonaRevision. DelegateTasks requires the full explicit cycle
    /// grant for both admission commit and delivery. No blocking lock acquisition.
    fn with_current_delivery(
        &self,
        _instance: &AssistantInstanceRef,
        _member: &VerifiedUserMembership,
        _revision: NonZeroU64,
        _expires_at: Timestamp,
        _capability: AssistantCapability,
        _deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        Err(HostError::Revoked)
    }

    /// Dedicated notebook and setup visits require Discover, ReadConversation
    /// and SendMessage together under the same ordered grant lock.
    fn with_current_notebook_delivery(
        &self,
        _instance: &AssistantInstanceRef,
        _member: &VerifiedUserMembership,
        _revision: NonZeroU64,
        _expires_at: Timestamp,
        _deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        Err(HostError::Revoked)
    }
}

/// Trusted reader for one already authorized instance. Calculate viewer
/// metadata only for the supplied device and only when its scope permits it.
pub trait AssistantPresentationProvider: Send + Sync {
    fn read_presentation(
        &self,
        instance: &AssistantInstanceRef,
        viewer: &VerifiedUserMembership,
        include_unread: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError>;

    /// Opt in to the separate persona reader. Must be nonblocking and local.
    fn persona_revision_available(&self) -> bool {
        false
    }

    /// The host holds the exact catalog record, coordinator and device
    /// authority here. Use the supplied record without reopening the catalog.
    /// Read the effective name and revision together from one snapshot.
    fn read_persona_revision(
        &self,
        _request: &AssistantPersonaRevisionRequest,
        _record: &crate::uia_catalog::PersonalUiaRecord,
        _viewer: &VerifiedUserMembership,
    ) -> Result<Option<AssistantPersonaRevisionReply>, HostError> {
        Ok(None)
    }
}

pub(super) struct MountedAssistantAuthority {
    issuer: NodeId,
    issuer_key_fingerprint: [u8; 32],
    coordinator: CoordinatorRef,
    grants: Arc<dyn AssistantGrantAuthority>,
    presentation: OnceLock<Arc<dyn AssistantPresentationProvider>>,
    setup: OnceLock<Arc<dyn AssistantSetupProvider>>,
    workbench: OnceLock<Arc<dyn AssistantWorkbenchProvider>>,
    learning: OnceLock<Arc<dyn AssistantLearningProvider>>,
    memory: OnceLock<Arc<dyn AssistantMemoryProvider>>,
    planning: OnceLock<Arc<dyn AssistantPlanningProvider>>,
    outreach: OnceLock<Arc<dyn AssistantOutreachProvider>>,
    scheduling: OnceLock<Arc<dyn AssistantSchedulingProvider>>,
    persona_editor: OnceLock<Arc<dyn AssistantPersonaEditorProvider>>,
    learning_control: OnceLock<Arc<dyn AssistantLearningControlProvider>>,
    chat_settings: OnceLock<Arc<dyn AssistantChatSettingsProvider>>,
    threads: OnceLock<Arc<dyn AssistantThreadsProvider>>,
    intents: OnceLock<Arc<dyn AssistantIntentsProvider>>,
    capabilities: OnceLock<Arc<dyn AssistantCapabilitiesProvider>>,
    provisioning: OnceLock<Arc<dyn AssistantProvisioningProvider>>,
    notices: OnceLock<Arc<dyn AssistantNoticesProvider>>,
    approvals: OnceLock<Arc<dyn AssistantApprovalsProvider>>,
    work_list: OnceLock<Arc<dyn AssistantWorkListProvider>>,
    work_control: OnceLock<Arc<dyn AssistantWorkControlProvider>>,
    watches: OnceLock<Arc<dyn AssistantWatchesProvider>>,
    contact: OnceLock<Arc<dyn AssistantContactProvider>>,
    policy: OnceLock<Arc<dyn AssistantPolicyProvider>>,
    devices: OnceLock<Arc<dyn AssistantDevicesProvider>>,
    notebook2: OnceLock<Arc<dyn AssistantNotebook2Provider>>,
    automation: OnceLock<Arc<dyn AssistantAutomationProvider>>,
    topics: OnceLock<Arc<dyn AssistantTopicsProvider>>,
    result_decision: OnceLock<Arc<dyn AssistantResultDecisionProvider>>,
    cooperation: OnceLock<Arc<dyn AssistantCooperationProvider>>,
    defense: OnceLock<Arc<dyn AssistantDefenseProvider>>,
    session_control: OnceLock<Arc<dyn AssistantSessionControlProvider>>,
    project: OnceLock<Arc<dyn AssistantProjectProvider>>,
    submit_v2: OnceLock<Arc<dyn AssistantSubmitV2Provider>>,
    history_v2: OnceLock<Arc<dyn AssistantHistoryV2Provider>>,
    turn_live: OnceLock<Arc<dyn AssistantTurnLiveProvider>>,
    attachment_put: OnceLock<Arc<dyn AssistantAttachmentPutProvider>>,
    attachment_read: OnceLock<Arc<dyn AssistantAttachmentReadProvider>>,
    attachment_capability: OnceLock<Arc<dyn AssistantAttachmentCapabilityProvider>>,
    job_status: OnceLock<Arc<dyn AssistantJobStatusProvider>>,
    work_driver_status: OnceLock<Arc<dyn AssistantWorkDriverStatusProvider>>,
    writer: OnceLock<writer::WriterMounts>,
    local: OnceLock<Arc<dyn LocalOwnerAuthority>>,
}

impl MountedAssistantAuthority {
    fn scope_for(&self, member: &VerifiedUserMembership) -> AssistantScope {
        AssistantScope {
            issuer: self.issuer.clone(),
            issuer_key_fingerprint: self.issuer_key_fingerprint,
            tenant: member.tenant.clone(),
            user_id: member.user_id.clone(),
        }
    }
}

enum PresentationView {
    Exact,
    Directory,
}

#[derive(PartialEq, Eq)]
struct PersonalCycleTarget {
    source: AssistantOwnerWorkReference,
    binding: crate::uia_catalog::PersonalUiaRecord,
}

/// One checked request and connection. Future adapters must revalidate at
/// delivery and establish a separate ordered commit gate before mutating.
#[derive(Clone, PartialEq, Eq)]
pub struct AssistantAdmission {
    connection: ConnectionId,
    instance: AssistantInstanceRef,
    member: VerifiedUserMembership,
    capability: AssistantCapability,
    notebook_access: bool,
    /// Only for a companion read. None without the right to answer.
    dod_answer_actor: Option<String>,
    effective_capabilities: Vec<AssistantCapability>,
    settings_scope: Option<harw_types::ContentDigest>,
    lifecycle_scope: Option<harw_types::ContentDigest>,
    cycle: Option<Arc<PersonalCycleTarget>>,
    grant_revision: NonZeroU64,
    expires_at: Timestamp,
}

impl AssistantAdmission {
    /// The actor of this device's own DoD answers, derived by the host.
    #[must_use]
    pub fn dod_answer_actor(&self) -> Option<&str> {
        self.dod_answer_actor.as_deref()
    }

    #[must_use]
    pub fn instance(&self) -> &AssistantInstanceRef {
        &self.instance
    }

    #[must_use]
    pub const fn grant_revision(&self) -> NonZeroU64 {
        self.grant_revision
    }

    /// Bound to this connection. The snapshot alone cannot authorize an effect.
    #[must_use]
    pub fn member(&self) -> &VerifiedUserMembership {
        &self.member
    }

    #[must_use]
    pub const fn expires_at(&self) -> Timestamp {
        self.expires_at
    }
}

fn unavailable() -> HostError {
    HostError::Denied("persistent UIA admission unavailable".into())
}

fn permits_client_capability(caps: ClientCaps, capability: AssistantCapability) -> bool {
    caps.observe
        && match capability {
            AssistantCapability::Discover
            | AssistantCapability::ReadConversation
            | AssistantCapability::ObserveActivity => true,
            AssistantCapability::ReadPersonaRevision => caps == ClientCaps::OBSERVE,
            AssistantCapability::SendMessage => caps.steer,
            _ => false,
        }
}

impl SessionHost {
    /// Mount the grant reader locally. This creates no listener, advertises
    /// no feature and grants no capability to existing clients.
    pub fn install_persistent_uia_admission(
        &self,
        trust: AssistantTrust,
        grants: Arc<dyn AssistantGrantAuthority>,
    ) -> Result<(), HostError> {
        if self.inner.user_memberships.get().is_none()
            || self.is_draining()
            || trust.issuer_key_fingerprint == [0; 32]
        {
            return Err(unavailable());
        }
        let coordinator = CoordinatorRef {
            node: trust.coordinator,
            key_fingerprint: trust.coordinator_key_fingerprint,
            epoch: NonZeroU64::new(self.epoch()).ok_or_else(unavailable)?,
        };
        coordinator.validate().map_err(|_| unavailable())?;
        self.inner
            .persistent_uia
            .set(MountedAssistantAuthority {
                issuer: trust.issuer,
                issuer_key_fingerprint: trust.issuer_key_fingerprint,
                coordinator,
                grants,
                presentation: OnceLock::new(),
                setup: OnceLock::new(),
                workbench: OnceLock::new(),
                learning: OnceLock::new(),
                memory: OnceLock::new(),
                planning: OnceLock::new(),
                outreach: OnceLock::new(),
                scheduling: OnceLock::new(),
                persona_editor: OnceLock::new(),
                learning_control: OnceLock::new(),
                chat_settings: OnceLock::new(),
                threads: OnceLock::new(),
                intents: OnceLock::new(),
                capabilities: OnceLock::new(),
                provisioning: OnceLock::new(),
                notices: OnceLock::new(),
                approvals: OnceLock::new(),
                work_list: OnceLock::new(),
                work_control: OnceLock::new(),
                watches: OnceLock::new(),
                contact: OnceLock::new(),
                policy: OnceLock::new(),
                devices: OnceLock::new(),
                notebook2: OnceLock::new(),
                automation: OnceLock::new(),
                topics: OnceLock::new(),
                result_decision: OnceLock::new(),
                cooperation: OnceLock::new(),
                defense: OnceLock::new(),
                session_control: OnceLock::new(),
                project: OnceLock::new(),
                submit_v2: OnceLock::new(),
                history_v2: OnceLock::new(),
                turn_live: OnceLock::new(),
                attachment_put: OnceLock::new(),
                attachment_read: OnceLock::new(),
                attachment_capability: OnceLock::new(),
                job_status: OnceLock::new(),
                work_driver_status: OnceLock::new(),
                writer: OnceLock::new(),
                local: OnceLock::new(),
            })
            .map_err(|_| unavailable())
    }

    /// Whether a dedicated presentation listener can serve its scoped route.
    #[must_use]
    pub fn persistent_uia_presentation_available(&self) -> bool {
        self.inner.persistent_uia.get().is_some_and(|authority| {
            authority.presentation.get().is_some()
                && self.admits_owner_epoch(authority.coordinator.epoch)
        })
    }

    /// Whether the dedicated listener can advertise read-only history.
    /// Each request still requires its own live ReadConversation grant.
    #[must_use]
    pub fn persistent_uia_history_available(&self) -> bool {
        self.inner.persistent_uia.get().is_some_and(|authority| {
            authority.presentation.get().is_some()
                && authority.writer.get().is_some()
                && self.admits_owner_epoch(authority.coordinator.epoch)
        })
    }

    /// Install one exact-instance presentation reader on the existing local
    /// authority. Endpoint composition and negotiation are separate.
    pub fn install_persistent_uia_presentation(
        &self,
        provider: Arc<dyn AssistantPresentationProvider>,
    ) -> Result<(), HostError> {
        if self.is_draining() {
            return Err(unavailable());
        }
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        authority
            .presentation
            .set(provider)
            .map_err(|_| unavailable())
    }
}

impl HostConnection {
    /// The future dedicated UIA client binder calls this for its authenticated
    /// Client listener before hello. The selected issuer's membership resolver
    /// and exact listener admission must already be mounted.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    #[doc(hidden)]
    pub fn bind_persistent_uia_client(
        &mut self,
        ingress: &harw_onion::AcceptedOnionIngress,
    ) -> bool {
        use std::sync::atomic::Ordering;

        let mounted = self.host.persistent_uia.get().is_some_and(|authority| {
            authority.presentation.get().is_some()
                && self
                    .host
                    .records
                    .is_current_epoch(authority.coordinator.epoch.get())
        });
        if !mounted
            || self.host.is_draining()
            || self.persistent_uia_client.is_some()
            || self.wire_minor.load(Ordering::Acquire) != 0
            || self.transport_admission.is_none()
            || self.require_transport_admission().is_err()
            || !self.is_persistent_uia_device()
            || !self.identity_is_current()
            || !ingress.is_client()
            || !ingress.publication().is_live()
        {
            return false;
        }
        let publication = ingress.publication().clone();
        self.persistent_uia_client = Some(Arc::new(move || publication.is_live()));
        true
    }

    fn is_persistent_uia_device(&self) -> bool {
        let identity = &self.identity;
        self.ordinary_presence
            && identity.zone == TrustZone::Remote
            && identity.strength == AuthStrength::MutualTls
            && identity.principal.kind() == PrincipalKind::Human
            && identity.principal.surface() == IngressSurface::Gateway
            && identity.agent.is_none()
            && identity.tenant.is_some()
            && identity.authenticated_node.is_some()
            && identity
                .device
                .as_ref()
                .is_some_and(|device| identity.principal.id() == format!("device:{device}"))
            && identity
                .authenticated_key_fingerprint
                .is_some_and(|pin| pin != [0; 32])
    }

    fn persistent_uia_authority(
        &self,
        capability: AssistantCapability,
    ) -> Result<&MountedAssistantAuthority, HostError> {
        let caps = self.granted()?;
        let permitted = if matches!(
            capability,
            AssistantCapability::Configure | AssistantCapability::ManageLifecycle
        ) {
            self.identity.principal.tier() == harw_types::PermissionTier::Owner
                && self.identity.caps.approve
                && self.persistent_uia_delivery.is_some()
                && caps
                    == (ClientCaps {
                        observe: true,
                        steer: true,
                        ..ClientCaps::NONE
                    })
        } else if capability == AssistantCapability::DelegateTasks {
            // The Assistant channel negotiates only observe and steer. The
            // independent approval opt-in is the authenticated device policy,
            // rechecked by the ordered carrier against the current enrollment.
            self.identity.principal.tier() == harw_types::PermissionTier::Owner
                && self.identity.caps.approve
                && self.persistent_uia_send.is_some()
                && self.persistent_uia_delivery.is_some()
                && permits_client_capability(caps, AssistantCapability::SendMessage)
        } else {
            permits_client_capability(caps, capability)
        };
        // The local origin has its own closed list and never uses the rules
        // of an enrolled device above.
        let allowed = (self.is_persistent_uia_device() && permitted)
            || (self.is_local_owner() && local::permits(caps, capability));
        if !allowed {
            return Err(unavailable());
        }
        let authority = self.host.persistent_uia.get().ok_or_else(unavailable)?;
        if capability == AssistantCapability::ReadPersonaRevision
            && (self.persistent_uia_delivery.is_none()
                || authority.writer.get().is_none()
                || !authority
                    .presentation
                    .get()
                    .is_some_and(|provider| provider.persona_revision_available()))
        {
            return Err(HostError::NotFound);
        }
        if self.host.is_draining()
            || self.transport_admission.is_none()
            || !self
                .persistent_uia_client
                .as_ref()
                .is_some_and(|current| current())
            || !self
                .host
                .records
                .is_current_epoch(authority.coordinator.epoch.get())
        {
            return Err(HostError::Revoked);
        }
        Ok(authority)
    }

    /// Check only a named instance for this connection. The instance's
    /// issuer, owner, tenant, device proof and coordinator are host derived.
    pub async fn admit_persistent_uia(
        &self,
        instance_id: AssistantInstanceId,
        capability: AssistantCapability,
    ) -> Result<AssistantAdmission, HostError> {
        // Only admit_personal_cycle can bind delegation to an exact source.
        if capability == AssistantCapability::DelegateTasks {
            return Err(unavailable());
        }
        self.admit_personal_capability(instance_id, capability)
            .await
    }

    async fn admit_personal_capability(
        &self,
        instance_id: AssistantInstanceId,
        capability: AssistantCapability,
    ) -> Result<AssistantAdmission, HostError> {
        self.admit_personal_read(instance_id, capability, false)
            .await
    }

    // Companion rights constrain access to a narrower read surface without
    // adding steer, approve or any other authority to its OBSERVE carrier.
    async fn admit_personal_read(
        &self,
        instance_id: AssistantInstanceId,
        capability: AssistantCapability,
        notebook_access: bool,
    ) -> Result<AssistantAdmission, HostError> {
        let authority = self.persistent_uia_authority(capability)?;
        let local = self.local_owner_proof().await?;
        let member = match &local {
            Some(proof) => proof.member.clone(),
            None => self
                .authenticated_membership()
                .await?
                .ok_or(HostError::NotFound)?,
        };
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: authority.scope_for(&member),
                instance_id,
            },
            coordinator: authority.coordinator.clone(),
        };
        instance.validate().map_err(|_| unavailable())?;
        if member.issued_revision == 0 {
            return Err(unavailable());
        }
        if local
            .as_ref()
            .is_some_and(|proof| notebook_access || proof.instance != instance.key)
        {
            return Err(HostError::NotFound);
        }
        let grants = Arc::clone(&authority.grants);
        let lookup = instance.clone();
        let binding = member.clone();
        let grant = tokio::task::spawn_blocking(move || grants.current_grant(&lookup, &binding))
            .await
            .map_err(|_| HostError::Storage("persistent UIA grant lookup stopped".into()))??
            .ok_or(HostError::NotFound)?;
        let unchanged = if local.is_some() {
            self.local_owner_proof().await? == local
        } else {
            self.authenticated_membership().await?.as_ref() == Some(&member)
        };
        if !unchanged {
            return Err(HostError::Revoked);
        }
        self.persistent_uia_authority(capability)?;
        let caps = self.granted()?;
        let now = Timestamp::now();
        if !grant.permits(&instance, &member, capability, now)
            || notebook_access
                && (capability != AssistantCapability::ReadConversation
                    || !grant.permits(&instance, &member, AssistantCapability::Discover, now)
                    || !grant.permits(&instance, &member, AssistantCapability::SendMessage, now))
        {
            return Err(HostError::NotFound);
        }
        Ok(AssistantAdmission {
            connection: self.identity.connection,
            instance,
            member,
            capability,
            notebook_access,
            // Kept out of ordinary admissions, which are compared as a whole.
            dod_answer_actor: (notebook_access && caps.observe)
                .then(|| self.dod_own_answers())
                .flatten(),
            cycle: None,
            // The base presentation remains compatible with existing readers.
            // Separate persona and delegation rights never enter its snapshot.
            effective_capabilities: [
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
                AssistantCapability::ObserveActivity,
            ]
            .into_iter()
            .filter(|&capability| {
                permits_client_capability(caps, capability)
                    && grant.capabilities.contains(&capability)
            })
            .collect(),
            settings_scope: grant.settings_scope,
            lifecycle_scope: grant.lifecycle_scope,
            grant_revision: grant.revision,
            expires_at: grant.expires_at,
        })
    }

    /// Return bounded presentation for one instance under its current
    /// Discover grant. Client input carries only the selected instance ID.
    pub async fn read_persistent_uia_presentation(
        &self,
        instance_id: AssistantInstanceId,
    ) -> Result<AssistantPresentationSnapshot, HostError> {
        let admission = self
            .admit_persistent_uia(instance_id, AssistantCapability::Discover)
            .await?;
        self.read_admitted_presentation(&admission, PresentationView::Exact)
            .await
    }

    async fn read_admitted_presentation(
        &self,
        admission: &AssistantAdmission,
        view: PresentationView,
    ) -> Result<AssistantPresentationSnapshot, HostError> {
        if admission.capability != AssistantCapability::Discover {
            return Err(HostError::Revoked);
        }
        let provider = self
            .persistent_uia_authority(AssistantCapability::Discover)?
            .presentation
            .get()
            .cloned()
            .ok_or_else(unavailable)?;
        let instance = admission.instance.clone();
        let viewer = admission.member.clone();
        let include_unread = matches!(view, PresentationView::Exact)
            && admission
                .effective_capabilities
                .contains(&AssistantCapability::ReadConversation);
        let writer = if include_unread {
            self.persistent_uia_authority(AssistantCapability::ReadConversation)?
                .writer_for(&instance)
                .cloned()
        } else {
            None
        };
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("persistent UIA presentation busy".into()))?;
        let mut snapshot = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut view = provider.read_presentation(&instance, &viewer, include_unread)?;
            if let Some(snapshot) = &mut view
                && let Some(writer) = writer
                && snapshot.instance == instance
                && snapshot
                    .capabilities
                    .contains(&AssistantCapability::ReadConversation)
                && snapshot.unread_count.is_none()
            {
                // Optional projection. A busy or corrupt history must never
                // fabricate a zero count or block other authorized surfaces.
                snapshot.unread_count = writer
                    .unread_count(&instance, snapshot.config_revision, &snapshot.definition)
                    .ok();
            }
            Ok::<_, HostError>(view)
        })
        .await
        .map_err(|_| HostError::Storage("persistent UIA presentation lookup stopped".into()))??
        .ok_or(HostError::NotFound)?;
        if snapshot.instance != admission.instance {
            return Err(HostError::NotFound);
        }
        snapshot
            .capabilities
            .retain(|capability| admission.effective_capabilities.contains(capability));
        if matches!(view, PresentationView::Directory) {
            snapshot.description = None;
            snapshot
                .capabilities
                .retain(|cap| *cap == AssistantCapability::Discover);
        }
        if !snapshot
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
        {
            snapshot.unread_count = None;
        }
        // No exact avatar retrieval authority is attached to this reader.
        snapshot.avatar = None;
        snapshot
            .validate()
            .map_err(|_| HostError::Protocol("invalid persistent UIA presentation".into()))?;
        self.revalidate_persistent_uia(admission).await?;
        Ok(snapshot)
    }

    /// Recheck the exact admission, including membership and grant changes.
    /// A reconnect must obtain its own admission.
    pub async fn revalidate_persistent_uia(
        &self,
        prior: &AssistantAdmission,
    ) -> Result<(), HostError> {
        if self.identity.connection != prior.connection {
            return Err(HostError::Revoked);
        }
        match self
            .admit_persistent_uia(prior.instance.key.instance_id.clone(), prior.capability)
            .await
        {
            Ok(current) if &current == prior => Ok(()),
            Ok(_) | Err(HostError::NotFound) => Err(HostError::Revoked),
            Err(error) => Err(error),
        }
    }
}
