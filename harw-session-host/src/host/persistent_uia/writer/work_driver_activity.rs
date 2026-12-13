//! Observe the lifecycle of one approved Personal UIA WorkDriver admission.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use harw_protocol::uia::{
    AssistantCapability, AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
};
use harw_types::DeviceId;

use super::super::{HostConnection, SessionHost, unavailable};
use super::{AssistantDeliveryGuard, AssistantDeliveryScope};
use crate::{HostError, membership::VerifiedUserMembership, uia_grants::AssistantMembershipGate};

/// The exact source membership verified against the durable work approval.
/// Retain its live authority separately from the recipient's activity grant.
pub struct AssistantWorkDriverOrigin {
    member: VerifiedUserMembership,
    membership: Arc<dyn AssistantMembershipGate>,
}

impl AssistantWorkDriverOrigin {
    #[must_use]
    pub fn new(
        member: VerifiedUserMembership,
        membership: Arc<dyn AssistantMembershipGate>,
    ) -> Self {
        Self { member, membership }
    }

    /// The caller holds the host's human decision lock and the ordered device
    /// policy guard. Both the in-memory and durable withdrawals fence writes.
    pub(super) fn with_current<T>(
        &self,
        revoked_devices: &Mutex<HashSet<DeviceId>>,
        effect: impl FnOnce() -> T,
    ) -> Result<T, HostError> {
        if revoked_devices
            .lock()
            .map_err(|_| HostError::Revoked)?
            .contains(&self.member.device)
        {
            return Err(HostError::Revoked);
        }
        let mut effect = Some(effect);
        let mut outcome = None;
        self.membership.with_current_member(&self.member, &mut || {
            let effect = effect.take().ok_or(HostError::Revoked)?;
            outcome = Some(effect());
            Ok(())
        })?;
        outcome.ok_or(HostError::Revoked)
    }
}

/// The viewer's independent ObserveActivity authority is held during the
/// callback. It must not be used as evidence of the original work approval.
pub trait AssistantWorkDriverStatusProvider: Send + Sync {
    fn read_work_driver_status(
        &self,
        request: &AssistantWorkDriverStatusRequest,
        viewer: &VerifiedUserMembership,
    ) -> Result<(AssistantWorkDriverStatusReply, AssistantWorkDriverOrigin), HostError>;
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
            let (reply, origin) = witness.with_bound_authority(|| {
                let (reply, origin) =
                    provider.read_work_driver_status(&request, &admission.member)?;
                if origin.member.tenant != admission.member.tenant
                    || origin.member.user_id != admission.member.user_id
                {
                    return Err(HostError::NotFound);
                }
                origin.with_current(&connection.host.revoked_devices, || ())?;
                Ok((reply, origin))
            })?;
            reply
                .validate_for(&request)
                .map_err(|_| HostError::NotFound)?;
            Ok((reply, witness.with_work_driver_origin(origin)))
        })
        .await
        .map_err(|_| unavailable())?
    }
}

#[cfg(test)]
mod tests {
    use harw_types::{NodeId, TenantId};

    use super::*;

    struct Memberships(Mutex<Vec<VerifiedUserMembership>>);

    impl AssistantMembershipGate for Memberships {
        fn with_current_member(
            &self,
            member: &VerifiedUserMembership,
            operation: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            let rows = self.0.lock().map_err(|_| HostError::Revoked)?;
            if !rows.contains(member) {
                return Err(HostError::Revoked);
            }
            operation()
        }
    }

    #[test]
    fn sampled_response_checks_origin_again_while_recipient_membership_remains_current()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = VerifiedUserMembership {
            user_id: "fixture-owner".into(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("source-device")?,
            node: NodeId::try_from_str("source-node")?,
            key_fingerprint: [1; 32],
            issued_revision: 1,
        };
        let recipient = VerifiedUserMembership {
            device: DeviceId::try_from_str("recipient-device")?,
            node: NodeId::try_from_str("recipient-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 2,
            ..source.clone()
        };
        let memberships = Arc::new(Memberships(Mutex::new(vec![
            source.clone(),
            recipient.clone(),
        ])));
        let origin = AssistantWorkDriverOrigin::new(source.clone(), memberships.clone());
        let revoked = Mutex::new(HashSet::new());
        let mut writes = 0;
        let pending = origin.with_current(&revoked, || {
            assert!(memberships.0.try_lock().is_err());
            writes += 1;
            std::task::Poll::<()>::Pending
        })?;
        assert!(pending.is_pending());
        // A later poll must reacquire the original binding. Reissuing the
        // same device does not keep a reply from the old binding alive.
        memberships.0.lock().map_err(|_| HostError::Revoked)?[0].issued_revision = 3;
        assert!(
            memberships
                .with_current_member(&recipient, &mut || Ok(()))
                .is_ok()
        );
        assert!(matches!(
            origin.with_current(&revoked, || writes += 1),
            Err(HostError::Revoked)
        ));
        assert_eq!(writes, 1);
        Ok(())
    }

    #[test]
    fn source_tombstone_fences_delivery_before_the_registry_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = VerifiedUserMembership {
            user_id: "fixture-owner".into(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("source-device")?,
            node: NodeId::try_from_str("source-node")?,
            key_fingerprint: [1; 32],
            issued_revision: 1,
        };
        let memberships = Arc::new(Memberships(Mutex::new(vec![source.clone()])));
        let origin = AssistantWorkDriverOrigin::new(source.clone(), memberships.clone());
        let revoked = Mutex::new(HashSet::from([source.device.clone()]));
        assert!(
            memberships
                .with_current_member(&source, &mut || Ok(()))
                .is_ok()
        );
        let mut wrote = false;
        assert!(matches!(
            origin.with_current(&revoked, || wrote = true),
            Err(HostError::Revoked)
        ));
        assert!(!wrote);
        Ok(())
    }
}
