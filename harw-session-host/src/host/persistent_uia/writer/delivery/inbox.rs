//! Explicit owner-scoped read state, with a fresh device grant on every call.

use std::{sync::Arc, task::Poll};

use harw_protocol::{
    ClientCaps, PortError,
    uia::{
        AssistantCapability as Cap, AssistantInboxReply, AssistantInboxRequest,
        presentation_initials,
    },
};
use harw_types::ContentDigest;

use super::super::history;
use super::{AssistantDeliveryGuard, HostConnection, unavailable};
use crate::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, ReadPosition},
};

/// Re-enter the exact delivery authority and approved avatar revision for
/// every outbound poll. Pending writes cannot retain a withdrawn artifact.
pub struct AssistantInboxDeliveryGuard {
    guard: AssistantDeliveryGuard,
    catalog: Arc<PersonalUiaCatalog>,
    avatar: (u64, Option<ContentDigest>),
    read: Option<ReadPosition>,
}

impl AssistantInboxDeliveryGuard {
    /// # Errors
    /// Refuses a retired carrier, replaced image, read cursor or changed scope.
    pub fn try_release(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        match self.guard.try_with_bound_authority(|| {
            let binding = &self.guard.binding;
            if self.catalog.avatar_stamp(binding)? != self.avatar
                || self.catalog.read_position(binding)? != self.read
            {
                return Err(HostError::Revoked);
            }
            Ok(transmit())
        })? {
            Poll::Ready(reply) => reply.map(Poll::Ready),
            Poll::Pending => Ok(Poll::Pending),
        }
    }
}

impl HostConnection {
    /// Read the shared unread count or explicitly acknowledge the exact
    /// latest visible item. A history fetch never changes the read horizon.
    pub async fn persistent_uia_inbox(
        self: &Arc<Self>,
        request: AssistantInboxRequest,
    ) -> Result<(AssistantInboxReply, AssistantInboxDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        if self.granted()? != ClientCaps::OBSERVE {
            return Err(unavailable());
        }
        let admission = self
            .admit_persistent_uia(
                request.instance.key.instance_id.clone(),
                Cap::ReadConversation,
            )
            .await?;
        if admission.instance != request.instance
            || !admission.member.matches(&self.identity)
            || request
                .grant_revision
                .is_some_and(|r| r != admission.grant_revision)
        {
            return Err(HostError::NotFound);
        }
        let authority = self.persistent_uia_authority(Cap::ReadConversation)?;
        let mount = authority
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        let provider = authority
            .presentation
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        let connection = Arc::clone(self);
        let permit = history::reader_permit()?;
        tokio::task::spawn_blocking(move || {
            let _slot = permit;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .ok_or(HostError::NotFound)?;
            let view = provider
                .read_presentation(&admission.instance, &admission.member, true)?
                .ok_or(HostError::NotFound)?;
            view.validate().map_err(|_| HostError::NotFound)?;
            if binding.definition != request.definition
                || binding.config_revision != request.config_revision
                || view.instance != request.instance
                || view.definition != request.definition
                || view.config_revision != request.config_revision
                || !view.capabilities.contains(&Cap::ReadConversation)
            {
                return Err(HostError::Revoked);
            }
            let scan = history::inbox_scan(&mount, &binding, request.through.as_ref())?;
            let (version, avatar_png) = mount.catalog.avatar_bytes(&binding)?;
            let avatar = (version, avatar_png.as_deref().map(ContentDigest::of));
            let reply = AssistantInboxReply {
                instance: admission.instance.clone(),
                definition: binding.definition.clone(),
                config_revision: binding.config_revision,
                grant_revision: admission.grant_revision,
                checked_at: jiff::Timestamp::now(),
                expires_at: admission.expires_at,
                unread_count: if request.through.is_some() {
                    0
                } else {
                    scan.unread
                },
                latest_unread: if request.through.is_some() {
                    None
                } else {
                    scan.latest_unread
                },
                initials: presentation_initials(&view.display_name),
                avatar_png,
                through: request.through.clone(),
            };
            reply
                .validate_for(&request)
                .map_err(|_| HostError::Revoked)?;
            let guard = connection.persistent_uia_delivery_guard_for_read(admission, binding)?;
            let read = guard.with_bound_authority(|| {
                let binding = &guard.binding;
                if mount.catalog.avatar_stamp(binding)? != avatar {
                    return Err(HostError::Revoked);
                }
                if let Some(latest) = request.through {
                    mount.catalog.advance_read_position(
                        binding,
                        scan.previous.as_ref(),
                        scan.head,
                        scan.digest,
                        latest,
                    )?;
                }
                let position = mount.catalog.read_position(binding)?;
                if reply.through.is_none() && position != scan.previous
                    || reply.through.is_some()
                        && position
                            .as_ref()
                            .is_none_or(|p| p.head != scan.head || p.digest != scan.digest)
                {
                    return Err(HostError::Revoked);
                }
                Ok(position)
            })?;
            let held = AssistantInboxDeliveryGuard {
                guard,
                catalog: Arc::clone(&mount.catalog),
                avatar,
                read,
            };
            Ok((reply, held))
        })
        .await
        .map_err(|_| unavailable())?
    }
}
