//! Transport classes: what an operator can require of a connection, and what
//! this crate observed on it.
//!
//! # Policy
//! A requirement is a minimum and only ever refuses more; it never selects or
//! enables a carrier. It lives on [`crate::LocalNode`] and is compared with
//! the class of the actual connection right after both nodes authenticated
//! and before the first application byte. An unknown class cannot arise:
//! every handshake entry of this crate names the class it observed.

use std::fmt;

/// Protection of one connection, weakest first. The derived order is the
/// policy order.
///
/// The class describes how the peers are authenticated and the bytes are
/// protected, not where they run: requiring [`Self::InProcess`] adds nothing,
/// and a node connection over loopback is still [`Self::RemoteTls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TransportClass {
    /// A call inside one process.
    InProcess,
    /// Local IPC whose peer process the kernel identifies.
    KernelIpc,
    /// Local IPC with kernel credentials, TLS and mutual key authentication.
    EncryptedIpc,
    /// TLS plus the mutual node handshake, over TCP or an Onion stream.
    RemoteTls,
    /// A payload sealed for its recipient above an authenticated transport.
    /// No carrier observes this, so requiring it refuses every node
    /// connection.
    RecipientE2ee,
}

impl TransportClass {
    /// Stable name, as written in the operator configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
            Self::KernelIpc => "kernel_ipc",
            Self::EncryptedIpc => "encrypted_ipc",
            Self::RemoteTls => "remote_tls",
            Self::RecipientE2ee => "recipient_e2ee",
        }
    }
}

impl fmt::Display for TransportClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The class of an authenticated connection of this crate. It has no public
/// constructor, so a caller can read a class but never claim one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedTransport(TransportClass);

impl ObservedTransport {
    /// A Unix stream of [`crate::workload_ipc`] after its key handshake.
    #[cfg(any(test, all(target_os = "linux", feature = "workload-ipc")))]
    pub(crate) const ENCRYPTED_IPC: Self = Self(TransportClass::EncryptedIpc);

    /// A stream after TLS and the mutual node handshake.
    pub(crate) const REMOTE_TLS: Self = Self(TransportClass::RemoteTls);

    /// The observed class.
    #[must_use]
    pub const fn class(self) -> TransportClass {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classes_are_ordered_and_named_weakest_first() {
        let classes = [
            (TransportClass::InProcess, "in_process"),
            (TransportClass::KernelIpc, "kernel_ipc"),
            (TransportClass::EncryptedIpc, "encrypted_ipc"),
            (TransportClass::RemoteTls, "remote_tls"),
            (TransportClass::RecipientE2ee, "recipient_e2ee"),
        ];
        assert!(classes.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for (class, name) in classes {
            assert_eq!(class.as_str(), name);
            assert_eq!(class.to_string(), name);
        }
    }

    #[test]
    fn test_no_carrier_observes_recipient_encryption() {
        for observed in [
            ObservedTransport::ENCRYPTED_IPC,
            ObservedTransport::REMOTE_TLS,
        ] {
            assert!(observed.class() < TransportClass::RecipientE2ee);
        }
    }
}
