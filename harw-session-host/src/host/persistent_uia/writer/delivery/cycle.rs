//! Admission for an independently reviewed personal cycle. The source is
//! untrusted metadata. The coordinator must verify the completed receipt
//! and the matching local approval before committing any admission.

use std::{sync::Arc, task::Poll};

use harw_protocol::uia::{AssistantCapability::DelegateTasks, AssistantOwnerWorkReference};

use super::{AssistantAdmission, AssistantDeliveryGuard, HostConnection, unavailable};
use crate::{
    HostError, canonical_persistent_uia_user_message_id, host::persistent_uia::PersonalCycleTarget,
};

impl HostConnection {
    /// Bind one preview or confirmation to this authenticated author, exact
    /// device grant, completed-message reference and current catalog record.
    /// The returned guard must cover every poll of the private response.
    pub async fn admit_personal_cycle(
        self: &Arc<Self>,
        source: &AssistantOwnerWorkReference,
    ) -> Result<(AssistantAdmission, AssistantDeliveryGuard), HostError> {
        source.validate().map_err(|_| unavailable())?;
        let mut admission = self
            .admit_personal_capability(source.instance.key.instance_id.clone(), DelegateTasks)
            .await?;
        if admission.instance != source.instance
            || canonical_persistent_uia_user_message_id(
                &admission.instance.key,
                &self.identity,
                &source.client_request_id,
            )? != source.user_message
        {
            return Err(HostError::NotFound);
        }
        let mount = self
            .persistent_uia_authority(DelegateTasks)?
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        let connection = Arc::clone(self);
        let source = source.clone();
        tokio::task::spawn_blocking(move || {
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .filter(|record| record.config_revision == source.config_revision)
                .ok_or(HostError::NotFound)?;
            let target = Arc::new(PersonalCycleTarget {
                source,
                binding: binding.clone(),
            });
            admission.cycle = Some(Arc::clone(&target));
            connection.with_current_personal_cycle(&admission, &target.source, || Ok(()))?;
            let delivery = AssistantDeliveryGuard {
                connection,
                admission: admission.clone(),
                binding,
                capability: DelegateTasks,
                work_driver_origin: None,
            };
            delivery.with_bound_authority(|| Ok(()))?;
            Ok((admission, delivery))
        })
        .await
        .map_err(|_| unavailable())?
    }

    /// Final short, synchronous admission commit only. The carrier, member,
    /// grant, epoch and catalog are already held. Do not re-enter those gates,
    /// verify receipts, perform network I/O or launch a worker here.
    pub fn with_current_personal_cycle<T>(
        &self,
        admission: &AssistantAdmission,
        source: &AssistantOwnerWorkReference,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let target = admission.cycle.as_ref().ok_or(HostError::Revoked)?;
        if admission.connection != self.identity.connection
            || !admission.member.matches(&self.identity)
            || admission.capability != DelegateTasks
            || &target.source != source
        {
            return Err(HostError::Revoked);
        }
        let carrier = self
            .persistent_uia_send
            .as_ref()
            .ok_or(HostError::Revoked)?;
        match self.try_with_ordered_personal_authority(
            admission,
            &target.binding,
            DelegateTasks,
            carrier,
            action,
        )? {
            Poll::Ready(value) => Ok(value),
            Poll::Pending => Err(HostError::Busy("personal cycle admission busy".into())),
        }
    }
}
