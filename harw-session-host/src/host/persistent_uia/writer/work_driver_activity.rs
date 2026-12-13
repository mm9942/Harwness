//! Observe the lifecycle of one approved Personal UIA WorkDriver admission.

use std::sync::Arc;

use harw_protocol::uia::{
    AssistantCapability, AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
};

use super::super::{HostConnection, SessionHost, unavailable};
use super::{AssistantDeliveryGuard, AssistantDeliveryScope};
use crate::{HostError, membership::VerifiedUserMembership};

/// The viewer's independent ObserveActivity authority is held during the
/// callback. It must not be used as evidence of the original work approval.
pub trait AssistantWorkDriverStatusProvider: Send + Sync {
    fn read_work_driver_status(
        &self,
        request: &AssistantWorkDriverStatusRequest,
        viewer: &VerifiedUserMembership,
    ) -> Result<AssistantWorkDriverStatusReply, HostError>;
}

impl SessionHost {
    pub fn install_persistent_uia_work_driver_status(
        &self,
        provider: Arc<dyn AssistantWorkDriverStatusProvider>,
    ) -> Result<(), HostError> {
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        if self.is_draining() || authority.writer.get().is_none() {
            return Err(unavailable());
        }
        authority
            .work_driver_status
            .set(provider)
            .map_err(|_| unavailable())
    }

    #[must_use]
    pub fn persistent_uia_work_driver_status_available(&self) -> bool {
        self.inner.persistent_uia.get().is_some_and(|authority| {
            authority.work_driver_status.get().is_some()
                && authority.writer.get().is_some()
                && self.admits_owner_epoch(authority.coordinator.epoch)
        })
    }
}

impl HostConnection {
    pub async fn read_persistent_uia_work_driver_status(
        self: &Arc<Self>,
        request: AssistantWorkDriverStatusRequest,
    ) -> Result<(AssistantWorkDriverStatusReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let capability = AssistantCapability::ObserveActivity;
        let admission = self
            .admit_persistent_uia(request.instance.key.instance_id.clone(), capability)
            .await?;
        if admission.instance != request.instance {
            return Err(HostError::NotFound);
        }
        let authority = self.persistent_uia_authority(capability)?;
        let provider = authority
            .work_driver_status
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        let mount = authority
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        let connection = Arc::clone(self);
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant activity read busy".into()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .filter(|binding| binding.config_revision == request.config_revision)
                .ok_or(HostError::NotFound)?;
            let witness = connection.delivery_guard(
                admission.clone(),
                binding,
                AssistantDeliveryScope::Activity,
            )?;
            let reply = witness.with_bound_authority(|| {
                provider.read_work_driver_status(&request, &admission.member)
            })?;
            reply
                .validate_for(&request)
                .map_err(|_| HostError::NotFound)?;
            Ok((reply, witness))
        })
        .await
        .map_err(|_| unavailable())?
    }
}
