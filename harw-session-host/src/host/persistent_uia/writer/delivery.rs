//! Held authority for releasing one already authorized personal response.

mod conversation;
mod cycle;
mod permissions;
mod review;
mod settings;
mod setup;
mod workbench;
pub use conversation::{
    AssistantAttachmentCapabilityProvider, AssistantAttachmentPutProvider,
    AssistantAttachmentReadProvider, AssistantConversationVisit, AssistantHistoryV2Details,
    AssistantHistoryV2Provider, AssistantHistoryV2Query, AssistantHistoryV2Read,
    AssistantSubmitV2Provider, AssistantTurnLiveProvider,
};
pub use review::{
    AssistantApprovalsProvider, AssistantAutomationProvider, AssistantCapabilitiesProvider,
    AssistantChatSettingsProvider, AssistantContactProvider, AssistantCooperationProvider,
    AssistantDefenseProvider, AssistantDevicesProvider, AssistantIntentsProvider,
    AssistantLearningControlProvider, AssistantLearningProvider, AssistantMemoryProvider,
    AssistantNotebook2Provider, AssistantNoticesProvider, AssistantOutreachProvider,
    AssistantPersonaEditorProvider, AssistantPlanningProvider, AssistantPolicyProvider,
    AssistantProjectProvider, AssistantProvisioningProvider, AssistantResultDecisionProvider,
    AssistantSchedulingProvider, AssistantSessionControlProvider, AssistantThreadsProvider,
    AssistantTopicsProvider, AssistantWatchesProvider, AssistantWorkControlProvider,
    AssistantWorkListProvider, PersistentUiaReviewTargets,
};
pub use setup::{
    AssistantNotebookDeliveryGuard, AssistantNotebookWitness, AssistantSetupProjection,
    AssistantSetupProvider, AssistantSetupStepsSource,
};
pub use workbench::{AssistantWorkbenchProjection, AssistantWorkbenchProvider};
mod inbox;
pub use inbox::AssistantInboxDeliveryGuard;
mod lifecycle;
mod status;

use std::{
    sync::{Arc, TryLockError, atomic::Ordering},
    task::Poll,
};

use harw_protocol::{PortError, uia::AssistantCapability};
use jiff::Timestamp;

use super::super::{AssistantAdmission, HostConnection, unavailable};
use super::{AssistantSendGate, AssistantSubmitHorizon, AssistantWorkDriverOrigin};
use crate::{HostError, uia_catalog::PersonalUiaRecord};

/// The authority needed for one response. A turn confirmation still
/// requires both conversation read and send rights.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AssistantDeliveryScope {
    History,
    TurnConfirmation,
    Activity,
    PersonaRevision,
}

impl AssistantDeliveryScope {
    fn capability(self) -> AssistantCapability {
        match self {
            Self::History => AssistantCapability::ReadConversation,
            Self::TurnConfirmation => AssistantCapability::SendMessage,
            Self::Activity => AssistantCapability::ObserveActivity,
            Self::PersonaRevision => AssistantCapability::ReadPersonaRevision,
        }
    }
}

/// Same-connection response witness. Contains neither the response nor a
/// transferable grant. Current authority is checked again on every release.
pub struct AssistantDeliveryGuard {
    connection: Arc<HostConnection>,
    admission: AssistantAdmission,
    binding: PersonalUiaRecord,
    capability: AssistantCapability,
    work_driver_origin: Option<AssistantWorkDriverOrigin>,
}

impl HostConnection {
    /// Bind the independently ordered delivery gate for a dedicated Assistant
    /// carrier, including read-only history clients. A normal session socket
    /// or ordinary transport liveness callback cannot arm this path.
    #[doc(hidden)]
    pub fn bind_persistent_uia_delivery_gate(
        &mut self,
        gate: AssistantSendGate,
    ) -> Result<(), HostError> {
        if self.wire_minor.load(Ordering::Acquire) != 0
            || self.persistent_uia_client.is_none()
            || self.transport_admission.is_none()
            || self.persistent_uia_delivery.is_some()
        {
            return Err(unavailable());
        }
        self.persistent_uia_delivery = Some(gate);
        Ok(())
    }

    /// Retain the exact endpoint, member, grant and catalog provenance from
    /// the authenticated read. A confirmation may use the consumed pre-turn
    /// proof because the resulting write is expected to advance the history.
    pub fn persistent_uia_delivery_guard(
        self: &Arc<Self>,
        proof: AssistantSubmitHorizon,
        scope: AssistantDeliveryScope,
    ) -> Result<AssistantDeliveryGuard, HostError> {
        if proof.history_only && scope != AssistantDeliveryScope::History {
            return Err(HostError::Revoked);
        }
        let AssistantSubmitHorizon {
            admission, binding, ..
        } = proof;
        self.delivery_guard(admission, binding, scope)
    }

    /// Retain the current read binding established by an authorized receipt
    /// lookup on this connection, independently of any earlier send carrier.
    pub(super) fn persistent_uia_delivery_guard_for_read(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        binding: PersonalUiaRecord,
    ) -> Result<AssistantDeliveryGuard, HostError> {
        self.delivery_guard(admission, binding, AssistantDeliveryScope::History)
    }

    pub(super) fn delivery_guard(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        binding: PersonalUiaRecord,
        scope: AssistantDeliveryScope,
    ) -> Result<AssistantDeliveryGuard, HostError> {
        let admission_capability = match scope {
            AssistantDeliveryScope::Activity | AssistantDeliveryScope::PersonaRevision => {
                scope.capability()
            }
            AssistantDeliveryScope::History | AssistantDeliveryScope::TurnConfirmation => {
                AssistantCapability::ReadConversation
            }
        };
        if admission.connection != self.identity.connection
            || admission.capability != admission_capability
            || binding.instance != admission.instance.key
            || binding.coordinator_node != admission.instance.coordinator.node
            || binding.coordinator_key != admission.instance.coordinator.key_fingerprint
            || self.persistent_uia_delivery.is_none()
        {
            return Err(HostError::Revoked);
        }
        self.persistent_uia_authority(scope.capability())?;
        Ok(AssistantDeliveryGuard {
            connection: Arc::clone(self),
            admission,
            binding,
            capability: scope.capability(),
            work_driver_origin: None,
        })
    }
}

impl AssistantDeliveryGuard {
    pub(super) fn with_work_driver_origin(mut self, origin: AssistantWorkDriverOrigin) -> Self {
        self.work_driver_origin = Some(origin);
        self
    }

    /// Run one synchronous transport decision while the original authority is
    /// held. A nonblocking socket poll may return Pending to its caller, but
    /// may not retain this guard across that wait. Every poll must re-enter.
    pub fn release(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        match self.try_release(transmit)? {
            Poll::Ready(()) => Ok(()),
            Poll::Pending => Err(PortError::Revoked),
        }
    }

    /// Check the entire authority chain for this single send poll. Only
    /// contention on an in-process policy mutex may defer the callback.
    /// The caller must arrange a bounded wake and re-enter from the start.
    pub fn try_release(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        match self.try_with_bound_authority(|| match &self.work_driver_origin {
            Some(origin) => origin.with_current(&self.connection.host.revoked_devices, transmit),
            None => Ok(transmit()),
        })? {
            Poll::Pending => Ok(Poll::Pending),
            Poll::Ready(result) => result.map(Poll::Ready),
        }
    }

    pub(super) fn with_bound_authority<T>(
        &self,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        match self.try_with_bound_authority(action)? {
            Poll::Pending => Err(HostError::Revoked),
            Poll::Ready(value) => Ok(value),
        }
    }

    fn try_with_bound_authority<T>(
        &self,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<Poll<T>, HostError> {
        let carrier = self
            .connection
            .persistent_uia_delivery
            .as_ref()
            .ok_or(HostError::Revoked)?;
        self.connection.try_with_ordered_personal_authority(
            &self.admission,
            &self.binding,
            self.capability,
            carrier,
            action,
        )
    }
}

impl HostConnection {
    // Delivery and a short cycle commit share one lock order. Never enter
    // both gates at once because the listener may share a single lock.
    fn try_with_ordered_personal_authority<T>(
        &self,
        admission: &AssistantAdmission,
        binding: &PersonalUiaRecord,
        capability: AssistantCapability,
        carrier: &AssistantSendGate,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<Poll<T>, HostError> {
        self.try_with_ordered_catalog(admission, capability, carrier, |catalog| {
            catalog.with_current_delivery(&admission.instance, binding, || {
                if capability == AssistantCapability::DelegateTasks
                    && !catalog.current_turn_route(binding)
                {
                    return Err(HostError::Revoked);
                }
                if Timestamp::now() >= admission.expires_at {
                    return Err(HostError::Revoked);
                }
                action()
            })
        })
    }

    // Only the last lock differs. Delivery holds a shared catalog snapshot.
    // Settings CAS takes an exclusive, nonblocking catalog lock and verifies
    // the entire snapshot before changing the approved choice.
    fn try_with_ordered_catalog<T>(
        &self,
        admission: &AssistantAdmission,
        capability: AssistantCapability,
        carrier: &AssistantSendGate,
        action: impl FnOnce(&crate::uia_catalog::PersonalUiaCatalog) -> Result<T, HostError>,
    ) -> Result<Poll<T>, HostError> {
        let authority = self.persistent_uia_authority(capability)?;
        let mount = authority
            .writer_for(admission.instance())
            .ok_or(HostError::Revoked)?;
        let host = &self.host;
        let _decision = match host.human_decision.try_lock() {
            Ok(held) => held,
            Err(TryLockError::WouldBlock) => return Ok(Poll::Pending),
            Err(TryLockError::Poisoned(_)) => return Err(HostError::Revoked),
        };
        if !self.identity_is_current() || host.is_draining() {
            return Err(HostError::Revoked);
        }

        let mut action = Some(action);
        let mut outcome = None;
        carrier(&mut || {
            // Same lock order as a personal write: host human policy, carrier
            // and its device policy, membership, grant, owner epoch, catalog.
            let mut deliver = || {
                let _owner = match host.owner_epoch_effect.try_lock() {
                    Ok(held) => held,
                    Err(TryLockError::WouldBlock) if outcome.is_none() => {
                        outcome = Some(Ok(Poll::Pending));
                        return Ok(());
                    }
                    Err(_) => return Err(HostError::Revoked),
                };
                mount.confirm_directory()?;
                host.records
                    .with_stable_epoch(admission.instance.coordinator.epoch.get(), || {
                        if outcome.is_some() || Timestamp::now() >= admission.expires_at {
                            return Err(HostError::Revoked);
                        }
                        let action = action.take().ok_or(HostError::Revoked)?;
                        outcome = Some(action(&mount.catalog).map(Poll::Ready));
                        Ok(())
                    })
                    .ok_or(HostError::Revoked)?
            };
            if admission.notebook_access {
                if capability != AssistantCapability::ReadConversation {
                    return Err(HostError::Revoked);
                }
                authority.grants.with_current_notebook_delivery(
                    &admission.instance,
                    &admission.member,
                    admission.grant_revision,
                    admission.expires_at,
                    &mut deliver,
                )
            } else {
                authority.grants.with_current_delivery(
                    &admission.instance,
                    &admission.member,
                    admission.grant_revision,
                    admission.expires_at,
                    capability,
                    &mut deliver,
                )
            }
        })?;
        outcome.ok_or(HostError::Revoked)?
    }
}
