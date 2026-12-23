//! One server memory for one message of a chat that runs on this phone.
//!
//! The host releases the text for exactly one processor. It stays in Rust,
//! inside an opaque ticket that works once, and is process memory only. The
//! ticket is bound to the approved destination and to the connection that
//! released it.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

use zeroize::Zeroizing;

use super::{MobileDeviceMemorySource, MobileDeviceMemoryUse};

/// Whether the connection that released a text is still the same one. It locks
/// the state of that connection: never call it while a lock is held here.
pub(crate) type Live = Arc<dyn Fn() -> bool + Send + Sync>;

/// A released server memory. No `Debug`: it holds the text.
pub(crate) struct HostedFact {
    pub(crate) space: String,
    pub(crate) fact: String,
    pub(crate) revision: u64,
    pub(crate) updated: String,
    pub(crate) assistant: String,
    pub(crate) text: Zeroizing<String>,
    pub(crate) until: Instant,
    /// Digest of the processor that the host released the text for.
    pub(crate) destination: String,
    pub(crate) live: Live,
}

impl HostedFact {
    pub(super) fn shown(&self) -> MobileDeviceMemoryUse {
        MobileDeviceMemoryUse {
            name: self.fact.clone(),
            revision: self.revision,
            source: Some(MobileDeviceMemorySource {
                assistant: self.assistant.clone(),
                space: self.space.clone(),
                fact: self.fact.clone(),
                updated: self.updated.clone(),
            }),
        }
    }

    /// Call it without a lock, see [`Live`].
    pub(super) fn usable(&self, destination: &str) -> bool {
        self.destination == destination && Instant::now() < self.until && (self.live)()
    }
}

/// Opaque: nothing can read the text, only one message can use it up.
#[derive(uniffi::Object)]
pub struct HostedFactTicket {
    fact: Mutex<Option<HostedFact>>,
}

impl HostedFactTicket {
    #[cfg(any(test, feature = "onion"))]
    pub(crate) fn new(fact: HostedFact) -> Arc<Self> {
        Arc::new(Self {
            fact: Mutex::new(Some(fact)),
        })
    }

    /// The second call finds nothing.
    pub(super) fn take(&self) -> Option<HostedFact> {
        self.fact
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}
