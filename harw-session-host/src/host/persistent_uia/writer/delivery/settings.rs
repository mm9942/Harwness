//! Device-granted read and exact menu CAS behind the same ordered gates as
//! delivery. A settings visit cannot alter its own grant or provider policy.

use std::{sync::Arc, task::Poll};

use harw_protocol::uia::{
    AssistantCapability::Configure, AssistantSettingsReply, AssistantSettingsRequest,
};

use super::{AssistantDeliveryGuard, HostConnection, unavailable};
use crate::{HostError, SessionHost};

impl SessionHost {
    /// Negotiation requires both presentation and a mounted catalog.
    #[must_use]
    pub fn persistent_uia_settings_available(&self) -> bool {
        self.persistent_uia_history_available()
    }
}

impl HostConnection {
    /// An exact settings read or CAS on this device. Every outgoing poll
    /// must still hold the returned grant and the resulting catalog revision.
    pub async fn persistent_uia_settings(
        self: &Arc<Self>,
        request: AssistantSettingsRequest,
    ) -> Result<(AssistantSettingsReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let admission = self
            .admit_personal_capability(request.instance.key.instance_id.clone(), Configure)
            .await?;
        if admission.instance != request.instance || !admission.member.matches(&self.identity) {
            return Err(HostError::NotFound);
        }
        let mount = self
            .persistent_uia_authority(Configure)?
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant settings busy".into()))?;
        let connection = Arc::clone(self);
        let active = Arc::new(());
        let attached = Arc::downgrade(&active);
        tokio::task::spawn_blocking(move || {
            let _slot = permit;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .ok_or(HostError::NotFound)?;
            if admission.settings_scope != Some(binding.settings_scope()?) {
                return Err(HostError::NotFound);
            }
            let (next, reply) = binding.prepare_settings(&request, admission.grant_revision)?;
            if request.change.is_some() {
                let carrier = connection
                    .persistent_uia_delivery
                    .as_ref()
                    .ok_or(HostError::Revoked)?;
                let result = connection.try_with_ordered_catalog(
                    &admission,
                    Configure,
                    carrier,
                    |catalog| {
                        if attached.strong_count() == 0 {
                            return Err(HostError::Revoked);
                        }
                        catalog.try_commit_settings(&binding, &next)
                    },
                )?;
                if matches!(result, Poll::Pending) {
                    return Err(HostError::Busy("Assistant configuration changed".into()));
                }
            }
            let guard = AssistantDeliveryGuard {
                connection,
                admission,
                binding: next,
                capability: Configure,
                work_driver_origin: None,
            };
            guard.with_bound_authority(|| Ok(()))?;
            Ok((reply, guard))
        })
        .await
        .map_err(|_| unavailable())?
    }
}
