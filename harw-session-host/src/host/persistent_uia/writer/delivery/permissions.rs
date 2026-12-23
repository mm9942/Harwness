//! Projection only. The permission check for each effect still belongs to
//! its own channel and rechecks every gate. Never enlarge old snapshots.

use std::sync::Arc;

use harw_protocol::{
    ClientCaps,
    uia::{AssistantCapability as Cap, AssistantPermissionsReply, AssistantPermissionsRequest},
};
use harw_types::PermissionTier;
use jiff::Timestamp;

use super::{AssistantDeliveryGuard, HostConnection, unavailable};
use crate::{HostError, uia_catalog::PersonalUiaState};

impl HostConnection {
    /// Compute the intersection of live device policy, grant, catalog and
    /// available routes. Hold the same ordering through response delivery.
    pub async fn persistent_uia_permissions(
        self: &Arc<Self>,
        request: AssistantPermissionsRequest,
    ) -> Result<(AssistantPermissionsReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        if self.granted()? != ClientCaps::OBSERVE {
            return Err(unavailable());
        }
        let admission = self
            .admit_personal_capability(request.instance.key.instance_id.clone(), Cap::Discover)
            .await?;
        if admission.instance != request.instance || !admission.member.matches(&self.identity) {
            return Err(HostError::NotFound);
        }
        let authority = self.persistent_uia_authority(Cap::Discover)?;
        let mount = authority
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        let persona = authority
            .presentation
            .get()
            .is_some_and(|p| p.persona_revision_available());
        let grants = Arc::clone(&authority.grants);
        let connection = Arc::clone(self);
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant access busy".into()))?;
        tokio::task::spawn_blocking(move || {
            let _slot = permit;
            let grant = grants
                .current_grant(&admission.instance, &admission.member)?
                .ok_or(HostError::NotFound)?;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .ok_or(HostError::NotFound)?;
            if binding.definition != request.definition
                || binding.config_revision != request.config_revision
                || !matches!(
                    binding.lifecycle.state,
                    PersonalUiaState::Active | PersonalUiaState::Paused
                )
                || grant.revision != admission.grant_revision
                || grant.expires_at != admission.expires_at
            {
                return Err(HostError::Revoked);
            }
            let now = Timestamp::now();
            let permits = |cap| grant.permits(&admission.instance, &admission.member, cap, now);
            if !permits(Cap::Discover) {
                return Err(HostError::Revoked);
            }
            let mut capabilities = vec![Cap::Discover];
            let owner = connection.identity.principal.tier() == PermissionTier::Owner
                && connection.identity.caps.approve
                && connection.identity.caps.steer;
            if permits(Cap::ReadConversation) {
                capabilities.push(Cap::ReadConversation);
            }
            if permits(Cap::ObserveActivity) {
                capabilities.push(Cap::ObserveActivity);
            }
            if persona && permits(Cap::ReadPersonaRevision) {
                capabilities.push(Cap::ReadPersonaRevision);
            }
            if owner
                && permits(Cap::ManageLifecycle)
                && grant.lifecycle_scope == Some(binding.lifecycle_scope()?)
            {
                capabilities.push(Cap::ManageLifecycle);
            }
            if binding.is_active()
                && connection.identity.caps.steer
                && permits(Cap::ReadConversation)
                && permits(Cap::SendMessage)
            {
                capabilities.push(Cap::SendMessage);
                if owner
                    && permits(Cap::Configure)
                    && grant.settings_scope == Some(binding.settings_scope()?)
                {
                    capabilities.push(Cap::Configure);
                }
                if owner && permits(Cap::DelegateTasks) {
                    capabilities.push(Cap::DelegateTasks);
                }
            }
            let reply = AssistantPermissionsReply {
                instance: admission.instance.clone(),
                definition: binding.definition.clone(),
                config_revision: binding.config_revision,
                grant_revision: grant.revision,
                checked_at: now,
                expires_at: grant.expires_at,
                capabilities,
            };
            reply
                .validate_for(&request)
                .map_err(|_| HostError::Revoked)?;
            let guard = AssistantDeliveryGuard {
                connection,
                admission,
                binding,
                capability: Cap::Discover,
                work_driver_origin: None,
            };
            guard.with_bound_authority(|| Ok(()))?;
            Ok((reply, guard))
        })
        .await
        .map_err(|_| unavailable())?
    }
}
