//! Direct child-information peers registered by an admitted owner attempt.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use harw_node_transport::{LivePinnedPeers, node_key_fingerprint};
use harw_protocol::e2ee::{SealedControlHeader, SealedControlPlane};
use harw_types::{ContentDigest, NodeId};
use tokio::sync::Notify;

use super::{InternalSealedChildInfoHandler, MAX_CONNECTION_TIME, MAX_PEERS, PIN_RECHECK};
use crate::ListenerError;

pub(super) struct Attempts {
    entries: Mutex<HashMap<NodeId, Entry>>,
    transport_pins: LivePinnedPeers,
    client_key: Option<[u8; 32]>,
    capacity: usize,
}

enum Entry {
    Active(Arc<AttemptPeer>),
    Retired {
        fingerprint: [u8; 32],
        retain_until: Instant,
    },
}

pub(super) struct AttemptPeer {
    fingerprint: [u8; 32],
    context: ContentDigest,
    pub(super) handler: Arc<dyn InternalSealedChildInfoHandler>,
    current: Box<dyn Fn() -> bool + Send + Sync>,
    withdrawn: AtomicBool,
    changed: Notify,
}

impl AttemptPeer {
    pub(super) fn admits_context(&self, header: &SealedControlHeader) -> bool {
        header.plane == SealedControlPlane::AgentInternal
            && &header.context_commitment == self.context.as_bytes()
    }

    pub(super) fn is_withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire)
    }

    fn withdraw(&self) {
        if !self.withdrawn.swap(true, Ordering::AcqRel) {
            self.changed.notify_waiters();
        }
    }

    pub(super) fn live(&self) -> bool {
        if self.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        if !(self.current)() {
            self.withdraw();
        }
        !self.withdrawn.load(Ordering::Acquire)
    }

    pub(super) async fn retired(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.live() {
                return;
            }
            tokio::select! {
                () = changed => {}
                () = tokio::time::sleep(PIN_RECHECK) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Future, ready},
        pin::Pin,
    };

    use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, NodeVerifier, PinnedPeers};

    use super::*;
    use crate::internal_probe::{InternalPeerAdmission, SealedChildInfoIntakeOutcome};

    struct Reject;

    impl InternalSealedChildInfoHandler for Reject {
        fn accept<'a>(
            &'a self,
            _: &'a InternalPeerAdmission,
            _: bytes::Bytes,
        ) -> Pin<Box<dyn Future<Output = SealedChildInfoIntakeOutcome> + Send + 'a>> {
            Box::pin(ready(SealedChildInfoIntakeOutcome::Rejected))
        }
    }

    #[tokio::test]
    async fn attempt_admission_is_context_scoped_and_withdrawal_is_sticky()
    -> Result<(), Box<dyn std::error::Error>> {
        let pins = LivePinnedPeers::new(PinnedPeers::new());
        let registry = Arc::new(Attempts::new(pins.clone(), None, 0));
        let node = NodeId::try_from_str("worker-a")?;
        let alias = NodeId::try_from_str("worker-b")?;
        let key = vec![3; ML_DSA_65_PUBLIC_KEY_LEN];
        let fingerprint = node_key_fingerprint(&key).ok_or("fingerprint unavailable")?;
        let context = ContentDigest::of(b"lease context");
        let current = Arc::new(AtomicBool::new(true));
        let registration =
            registry.register(node.clone(), key.clone(), context, Arc::new(Reject), {
                let current = current.clone();
                move || current.load(Ordering::Acquire)
            })?;
        assert!(pins.is_known(&node));
        let peer = registry
            .get(&node, fingerprint)
            .ok_or("registration missing")?;
        assert!(peer.live());
        let mut header = SealedControlHeader {
            plane: SealedControlPlane::AgentInternal,
            context_commitment: *context.as_bytes(),
            sender_credential: [1; 32],
            recipient_credential: [2; 32],
            message_id: [4; 16],
            sequence: 0,
            issued_at_ms: 10,
            expires_at_ms: 20,
            envelope_len: 1,
        };
        assert!(peer.admits_context(&header));
        header.context_commitment[0] ^= 1;
        assert!(!peer.admits_context(&header));
        assert!(
            registry
                .register(
                    alias.clone(),
                    key.clone(),
                    context,
                    Arc::new(Reject),
                    || true
                )
                .is_err()
        );
        current.store(false, Ordering::Release);
        assert!(!peer.live());
        current.store(true, Ordering::Release);
        assert!(!peer.live());
        drop(registration);
        assert!(!pins.is_known(&node));
        assert!(registry.get(&node, fingerprint).is_none());
        assert!(
            registry
                .register(alias, key, context, Arc::new(Reject), || true)
                .is_err()
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), peer.retired()).await?;
        Ok(())
    }
}

/// Retaining this owner handle permits the exact attempt to connect while its
/// currentness check passes. Dropping it withdraws admission immediately.
pub struct ChildInfoAttemptRegistration {
    registry: Arc<Attempts>,
    node: NodeId,
    peer: Arc<AttemptPeer>,
}

impl Drop for ChildInfoAttemptRegistration {
    fn drop(&mut self) {
        self.peer.withdraw();
        let Ok(mut entries) = self.registry.entries.lock() else {
            return;
        };
        let Some(entry) = entries.get_mut(&self.node) else {
            return;
        };
        if matches!(entry, Entry::Active(peer) if Arc::ptr_eq(peer, &self.peer)) {
            self.registry
                .transport_pins
                .unpin_exact(&self.node, self.peer.fingerprint);
            *entry = Entry::Retired {
                fingerprint: self.peer.fingerprint,
                // Requests on any handshake already in flight must end before
                // the same identity or key may be considered under another grant.
                retain_until: Instant::now() + MAX_CONNECTION_TIME,
            };
        }
    }
}

impl Attempts {
    pub(super) fn new(
        transport_pins: LivePinnedPeers,
        client_key: Option<[u8; 32]>,
        fixed_count: usize,
    ) -> Self {
        Self {
            entries: Mutex::default(),
            transport_pins,
            client_key,
            capacity: MAX_PEERS.saturating_sub(fixed_count),
        }
    }

    pub(super) fn register(
        self: &Arc<Self>,
        node: NodeId,
        key: Vec<u8>,
        context: ContentDigest,
        handler: Arc<dyn InternalSealedChildInfoHandler>,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<ChildInfoAttemptRegistration, ListenerError> {
        let fingerprint = node_key_fingerprint(&key).ok_or(ListenerError::UnknownPeer)?;
        if self.client_key == Some(fingerprint) || context.as_bytes() == &[0; 32] || !current() {
            return Err(ListenerError::UnknownPeer);
        }
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| ListenerError::UnknownPeer)?;
        let now = Instant::now();
        entries.retain(|_, entry| !matches!(entry, Entry::Retired { retain_until, .. } if now >= *retain_until));
        if entries.len() >= self.capacity || entries.contains_key(&node)
            || entries.values().any(|entry| matches!(entry, Entry::Retired { fingerprint: old, .. } if *old == fingerprint))
            || !self.transport_pins.pin_new(node.clone(), key)
        {
            return Err(ListenerError::UnknownPeer);
        }
        let peer = Arc::new(AttemptPeer {
            fingerprint,
            context,
            handler,
            current: Box::new(current),
            withdrawn: AtomicBool::new(false),
            changed: Notify::new(),
        });
        entries.insert(node.clone(), Entry::Active(Arc::clone(&peer)));
        Ok(ChildInfoAttemptRegistration {
            registry: Arc::clone(self),
            node,
            peer,
        })
    }

    pub(super) fn get(&self, node: &NodeId, fingerprint: [u8; 32]) -> Option<Arc<AttemptPeer>> {
        let entries = self.entries.lock().ok()?;
        match entries.get(node)? {
            Entry::Active(peer) if peer.fingerprint == fingerprint => Some(Arc::clone(peer)),
            _ => None,
        }
    }
}
