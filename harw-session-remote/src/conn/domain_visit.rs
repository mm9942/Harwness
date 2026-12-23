//! A visit belongs to all ports wrapping one live Session. The socket keeps
//! only a weak reference, so a connection manager never owns its own leases.
//! Releasing the last port retires failed negotiations as well as sockets.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use harw_protocol::{PortError, channel::ClientChannel};

use crate::{
    ConnectFailure, ConnectFailureKind, ConnectStage, RemoteConnection,
    channel_manager::{ChannelKey, ChannelManager, UniqueChannelLease},
};

/// Local ownership of the optional channels of an authenticated Session.
/// This value is never serialized or interpreted as a permission.
pub struct DomainVisit {
    purpose: u64,
    pinned: Mutex<HashMap<ClientChannel, UniqueChannelLease<RemoteConnection>>>,
    #[cfg(feature = "onion")]
    managed: Mutex<
        HashMap<ClientChannel, (Arc<crate::rollover::MountedRollover>, crate::ConnectOptions)>,
    >,
}

impl DomainVisit {
    pub(crate) fn acquire(slot: &Mutex<Weak<Self>>) -> Result<Arc<Self>, PortError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = slot.lock().map_err(|_| PortError::Revoked)?;
        if let Some(visit) = current.upgrade() {
            return Ok(visit);
        }
        let purpose = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| PortError::Revoked)?;
        let visit = Arc::new(Self {
            purpose,
            pinned: Mutex::default(),
            #[cfg(feature = "onion")]
            managed: Mutex::default(),
        });
        *current = Arc::downgrade(&visit);
        Ok(visit)
    }

    /// Unique process-local visit scope used in the authenticated manager key.
    #[must_use]
    pub fn purpose(&self) -> u64 {
        self.purpose
    }

    /// Own the exact key before beginning acquisition, including cancellation
    /// and negative outcomes. A changed route needs a new Session.
    ///
    /// # Errors
    /// Denies reuse of this visit for another channel or network.
    pub fn retain(
        &self,
        channel: ClientChannel,
        manager: &ChannelManager<RemoteConnection>,
        key: &ChannelKey,
    ) -> Result<(), ConnectFailure> {
        let retired =
            || ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Cancelled);
        if channel.domain_route().is_none() {
            return Err(retired());
        }
        let mut leases = self.pinned.lock().map_err(|_| retired())?;
        let lease = leases
            .entry(channel)
            .or_insert_with(|| manager.lease_unique(key.clone()));
        if lease.key() != key {
            return Err(retired());
        }
        Ok(())
    }

    /// Reopen a static auxiliary domain after an Android network change
    /// while the same authenticated Session and its route owner remain live.
    ///
    /// # Errors
    /// Refuses a retired epoch or any change to the original authority.
    #[cfg(feature = "onion")]
    pub fn retain_after_platform_change(
        &self,
        channel: ClientChannel,
        manager: &ChannelManager<RemoteConnection>,
        key: &ChannelKey,
    ) -> Result<(), ConnectFailure> {
        let mut leases = self.pinned.lock().map_err(|_| {
            ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Cancelled)
        })?;
        match leases.entry(channel) {
            std::collections::hash_map::Entry::Occupied(mut held) => {
                held.get_mut().retain_pinned_network(manager, channel, key)
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let mut held = manager.lease_unique(key.clone());
                held.retain_pinned_network(manager, channel, key)?;
                slot.insert(held);
                Ok(())
            }
        }
    }

    #[cfg(feature = "onion")]
    pub(crate) fn retain_managed(
        &self,
        channel: ClientChannel,
        owner: &Arc<crate::rollover::MountedRollover>,
        options: &crate::ConnectOptions,
    ) -> Result<(), PortError> {
        let mut leases = self.managed.lock().map_err(|_| PortError::Revoked)?;
        let (original, _) = leases
            .entry(channel)
            .or_insert_with(|| (owner.clone(), options.clone()));
        if !Arc::ptr_eq(original, owner) {
            return Err(PortError::Revoked);
        }
        Ok(())
    }
}

#[cfg(feature = "onion")]
impl Drop for DomainVisit {
    fn drop(&mut self) {
        let leases = self
            .managed
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (channel, (owner, options)) in leases.drain() {
            owner.retire_visit(channel, &self.purpose.to_be_bytes(), &options);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_live_session_owner_can_share_the_visit_scope() -> Result<(), PortError> {
        let slot = Mutex::new(Weak::new());
        let first = DomainVisit::acquire(&slot)?;
        let second = DomainVisit::acquire(&slot)?;
        assert!(Arc::ptr_eq(&first, &second));
        let scope = first.purpose();
        drop(first);
        assert!(Arc::ptr_eq(&second, &DomainVisit::acquire(&slot)?));
        drop(second);
        assert_ne!(scope, DomainVisit::acquire(&slot)?.purpose());
        Ok(())
    }
}
