//! Owner-only state control under the ordered membership, grant, carrier,
//! epoch and catalog gates. A change has exactly one durable revision.

use harw_protocol::uia::{
    AssistantCapability::ManageLifecycle, AssistantLifecycleAction, AssistantLifecycleReply,
    AssistantLifecycleRequest,
};
use jiff::Timestamp;
use std::{sync::Arc, task::Poll};

use super::{AssistantDeliveryGuard, HostConnection, unavailable};
use crate::{
    HostError, SessionHost,
    uia_catalog::{LifecycleChange, PersonalUiaRecord},
};

impl SessionHost {
    /// Negotiation requires a mounted presentation and canonical writer.
    #[must_use]
    pub fn persistent_uia_lifecycle_available(&self) -> bool {
        self.persistent_uia_history_available()
    }
}

fn reviewed(
    request: &AssistantLifecycleRequest,
    binding: &PersonalUiaRecord,
    revision: std::num::NonZeroU64,
) -> Result<Option<LifecycleChange>, HostError> {
    if request.instance.key != binding.instance
        || request.instance.coordinator.node != binding.coordinator_node
        || request.instance.coordinator.key_fingerprint != binding.coordinator_key
        || !binding
            .lifecycle
            .visible_at(request.instance.coordinator.epoch)
        || request.definition != binding.definition
        || request.config_revision != binding.config_revision
    {
        return Err(HostError::NotFound);
    }
    let Some(change) = &request.change else {
        return Ok(None);
    };
    if change.grant_revision != revision {
        return Err(HostError::Revoked);
    }
    match (binding.is_active(), change.action) {
        (true, AssistantLifecycleAction::Pause) => Ok(Some(LifecycleChange::Pause)),
        (false, AssistantLifecycleAction::Resume) => Ok(Some(LifecycleChange::Resume)),
        _ => Err(HostError::Revoked),
    }
}

impl HostConnection {
    /// One independent lifecycle read or one transition, followed by a
    /// delivery witness for the resulting revision and original exact grant.
    pub async fn persistent_uia_lifecycle(
        self: &Arc<Self>,
        request: AssistantLifecycleRequest,
    ) -> Result<(AssistantLifecycleReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let admission = self
            .admit_personal_capability(request.instance.key.instance_id.clone(), ManageLifecycle)
            .await?;
        if admission.instance != request.instance || !admission.member.matches(&self.identity) {
            return Err(HostError::NotFound);
        }
        let mount = self
            .persistent_uia_authority(ManageLifecycle)?
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant lifecycle busy".into()))?;
        let connection = Arc::clone(self);
        let current = Arc::new(());
        let attached = Arc::downgrade(&current);
        tokio::task::spawn_blocking(move || {
            let _slot = permit;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .ok_or(HostError::NotFound)?;
            let revision = admission.grant_revision;
            if admission.lifecycle_scope != Some(binding.lifecycle_scope()?) {
                return Err(HostError::NotFound);
            }
            let change = reviewed(&request, &binding, revision)?;
            let next = if let Some(change) = change {
                let carrier = connection
                    .persistent_uia_delivery
                    .as_ref()
                    .ok_or(HostError::Revoked)?;
                let result = connection.try_with_ordered_catalog(
                    &admission,
                    ManageLifecycle,
                    carrier,
                    |catalog| {
                        // This is a new custody check on the mounted catalog, under
                        // the live epoch. The operator never sends a host pin.
                        if catalog.read_for_coordinator(&admission.instance)?.as_ref()
                            != Some(&binding)
                            || Timestamp::now() >= admission.expires_at
                            || attached.strong_count() == 0
                        {
                            return Err(HostError::Revoked);
                        }
                        catalog.change_lifecycle(
                            &binding,
                            change,
                            admission.instance.coordinator.epoch,
                            binding.lifecycle.host,
                        )
                    },
                )?;
                let Poll::Ready(value) = result else {
                    return Err(HostError::Busy("Assistant lifecycle changed".into()));
                };
                value
            } else {
                binding
            };
            let reply = AssistantLifecycleReply {
                instance: request.instance.clone(),
                definition: next.definition.clone(),
                config_revision: next.config_revision,
                grant_revision: revision,
                paused: !next.is_active(),
            };
            reply.validate_for(&request).map_err(|_| unavailable())?;
            let guard = AssistantDeliveryGuard {
                connection,
                admission,
                binding: next,
                capability: ManageLifecycle,
                work_driver_origin: None,
            };
            guard.with_bound_authority(|| Ok(()))?;
            Ok((reply, guard))
        })
        .await
        .map_err(|_| unavailable())?
    }
}
