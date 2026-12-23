//! Producer custody of sealed files for one leased attempt.
//!
//! Nothing calls this yet: no reviewed transport carries sealed objects, and
//! [`ObjectOutbox::open`] is refused while no protocol review is recorded.

use std::path::Path;

use harw_protocol::e2ee::{
    MAX_SEALED_CONTROL_LIFETIME_MS,
    context::SealedControlContext,
    object::{SEALED_OBJECT_CHANNEL, SEALED_OBJECT_OPERATION},
};
use harw_session_remote::{
    ConnectCancellation,
    endpoint_credentials::{
        EndpointCredentialError, EndpointUse, SealedDeliveryError, SealedObjectAdmission,
        SealedObjectAllocation, SealedObjectProtocol, SealedObjectStore, seal_object,
    },
};

use super::{Grant, Sender};

impl Grant {
    /// The same grant and work fence, for the object operation only.
    fn object_context(&self) -> SealedControlContext<'_> {
        SealedControlContext {
            channel: SEALED_OBJECT_CHANNEL,
            operation: SEALED_OBJECT_OPERATION,
            ..self.context()
        }
    }
}

/// Retained ciphertext of one grant. It exists only under a recorded review.
pub(super) struct ObjectOutbox {
    protocol: SealedObjectProtocol,
    store: SealedObjectStore,
}

impl ObjectOutbox {
    /// The review gate comes first, before `root` is touched.
    pub(super) fn open(root: &Path) -> Result<Self, SealedDeliveryError> {
        let protocol =
            SealedObjectProtocol::reviewed().map_err(|_| SealedDeliveryError::NotAdmitted)?;
        let store = SealedObjectStore::open_or_provision(root)?;
        Ok(Self { protocol, store })
    }
}

impl Sender {
    /// Seal one file for the recipient of this grant and keep its ciphertext.
    ///
    /// `Duplicate` means that this object version is already retained. It is
    /// not sealed again; a resend uses the retained bytes.
    pub(super) fn retain_object(
        &self,
        outbox: &ObjectOutbox,
        name: &str,
        bytes: &[u8],
        object_id: [u8; 16],
        version: u64,
        stop: &ConnectCancellation,
    ) -> Result<(), SealedDeliveryError> {
        use SealedDeliveryError::{Conflict, Duplicate, NotAdmitted};
        self.policy
            .with_lease(|| {
                let grant = &self.policy.grant;
                let now = self
                    .policy
                    .time()
                    .filter(|_| !stop.is_cancelled())
                    .ok_or(NotAdmitted)?;
                let (sender, recipient) = self
                    .credentials
                    .resolve_for(grant, now, EndpointUse::SealedObject)
                    .ok_or(NotAdmitted)?;
                if outbox
                    .store
                    .retained_manifest(grant.sender.credential, &object_id, version)?
                    .is_some()
                {
                    return Err(Duplicate);
                }
                outbox.store.retire_expired(now)?;
                let expires_at_ms = now
                    .saturating_add(MAX_SEALED_CONTROL_LIFETIME_MS)
                    .min(sender.valid_until_ms())
                    .min(recipient.valid_until_ms())
                    .min(grant.valid_until_ms.get());
                let context = grant.object_context();
                let object = seal_object(
                    &outbox.protocol,
                    &[SealedObjectAdmission {
                        sender: &sender,
                        recipient: &recipient,
                        context: &context,
                    }],
                    &SealedObjectAllocation {
                        object_id,
                        version,
                        issued_at_ms: now,
                        expires_at_ms,
                    },
                    &self.credentials.signer,
                    name,
                    bytes,
                    now,
                    || {
                        !stop.is_cancelled()
                            && self.policy.time().is_some_and(|now| now < expires_at_ms)
                            && self.policy.custody_current()
                    },
                )
                .map_err(|error| match error {
                    EndpointCredentialError::Invalid => Conflict,
                    EndpointCredentialError::NotAdmitted => NotAdmitted,
                })?;
                outbox.store.retain(&object)
            })
            .unwrap_or(Err(NotAdmitted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_is_refused_without_a_review_and_creates_nothing()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        assert_eq!(
            ObjectOutbox::open(&root.path().join("objects")).err(),
            Some(SealedDeliveryError::NotAdmitted)
        );
        assert_eq!(std::fs::read_dir(root.path())?.count(), 0);
        Ok(())
    }
}
