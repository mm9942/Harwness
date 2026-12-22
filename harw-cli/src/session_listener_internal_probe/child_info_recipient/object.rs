//! Recipient custody of sealed files for one admitted work attempt.
//!
//! Nothing calls this yet: no reviewed transport carries sealed objects, and
//! [`ObjectRecipient::open`] is refused while no protocol review is recorded.

use std::{
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use harw_node_listener::internal_probe::{InternalPeerAdmission, InternalProbeIntake};
use harw_protocol::e2ee::{
    context::SealedControlContext,
    object::{SEALED_OBJECT_CHANNEL, SEALED_OBJECT_OPERATION},
};
use harw_session_remote::endpoint_credentials::{
    AuthenticatedSealedObject, EndpointCredentialError, EndpointUse, PublishedObject,
    SealedDeliveryError, SealedObjectAdmission, SealedObjectProtocol, SealedObjectStore,
    VerifiedEndpointCredential, authenticate_sealed_object,
};

use super::{
    ChildInfoOwner, Grant, GrantDeadline, Recipient, RecipientKeys, credentials_for, validate_grant,
};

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

/// Staging and publication of objects under one grant.
pub(super) struct ObjectRecipient<O> {
    receiver: Recipient<O, RecipientKeys, SealedObjectStore>,
    protocol: SealedObjectProtocol,
    published: PathBuf,
}

impl<O: ChildInfoOwner> ObjectRecipient<O> {
    /// The review gate comes first, before any path is touched. `published`
    /// must already exist as a private directory of this owner.
    pub(super) fn open(
        intake: &InternalProbeIntake,
        grant: Grant,
        sender_transport_key: &[u8],
        keys: RecipientKeys,
        owner: O,
        staging: &Path,
        published: PathBuf,
    ) -> Result<Self, String> {
        let protocol = SealedObjectProtocol::reviewed().map_err(|error| error.to_string())?;
        validate_grant(intake, &grant, sender_transport_key)?;
        let deadline = GrantDeadline::observe(grant.valid_until_ms.get());
        let time = deadline
            .effective_time()
            .filter(|now| *now < grant.valid_until_ms.get() && deadline.is_live())
            .ok_or("sealed object grant expired")?;
        let _ = resolve_credentials(&grant, &keys, time)?;
        let retained = [grant.journal.as_path(), grant.checkpoint_floor.as_path()];
        if !are_separate(&[staging, &published], &retained) {
            return Err("sealed object directories overlap".into());
        }
        let ledger =
            SealedObjectStore::open_or_provision(staging).map_err(|error| error.to_string())?;
        Ok(Self {
            receiver: Recipient {
                grant,
                keys,
                owner,
                ledger,
                deadline,
                io: Mutex::new(()),
            },
            protocol,
            published,
        })
    }

    pub(super) fn accept_manifest(
        &self,
        peer: &InternalPeerAdmission,
        manifest: &[u8],
    ) -> Result<(), SealedDeliveryError> {
        let store = &self.receiver.ledger;
        self.with_object(
            manifest,
            || self.receiver.resolves_peer(peer),
            |object, _| {
                let now = self
                    .receiver
                    .time()
                    .ok_or(SealedDeliveryError::NotAdmitted)?;
                store.retire_expired(now)?;
                store.remove_unlisted_chunks()?;
                store.stage_manifest(object)
            },
        )
    }

    /// A chunk that does not match is refused alone. What is staged stays.
    pub(super) fn accept_chunk(
        &self,
        peer: &InternalPeerAdmission,
        manifest: &[u8],
        index: u32,
        chunk: &[u8],
    ) -> Result<(), SealedDeliveryError> {
        self.with_object(
            manifest,
            || self.receiver.resolves_peer(peer),
            |object, _| self.receiver.ledger.stage_chunk(object, index, chunk),
        )
    }

    pub(super) fn missing(
        &self,
        peer: &InternalPeerAdmission,
        manifest: &[u8],
    ) -> Result<Vec<u32>, SealedDeliveryError> {
        self.with_object(
            manifest,
            || self.receiver.resolves_peer(peer),
            |object, _| self.receiver.ledger.missing_chunks(object),
        )
    }

    /// Local completion of a staged object. The sender's connection may
    /// already be gone; the grant and its attempt must still be live.
    pub(super) fn publish(&self, manifest: &[u8]) -> Result<PublishedObject, SealedDeliveryError> {
        self.with_object(
            manifest,
            || true,
            |object, current| {
                self.receiver.ledger.publish(
                    object,
                    &self.receiver.keys.recipient,
                    &self.published,
                    &|| self.receiver.time(),
                    current,
                )
            },
        )
    }

    /// Hold the attempt and check everything again for each single step. When
    /// the grant itself has ended, the staged ciphertext is removed. A peer
    /// that is not admitted cannot cause that.
    fn with_object<T>(
        &self,
        manifest: &[u8],
        admitted: impl Fn() -> bool,
        effect: impl FnOnce(
            &AuthenticatedSealedObject<'_>,
            &dyn Fn() -> bool,
        ) -> Result<T, SealedDeliveryError>,
    ) -> Result<T, SealedDeliveryError> {
        use SealedDeliveryError::{Conflict, NotAdmitted, Storage};
        let receiver = &self.receiver;
        let _io = receiver.io.lock().map_err(|_| Storage)?;
        if !admitted() {
            return Err(NotAdmitted);
        }
        let outcome = receiver
            .owner
            .with_live_attempt(&receiver.grant, || {
                let now = receiver.time()?;
                let (sender, recipient) =
                    resolve_credentials(&receiver.grant, &receiver.keys, now).ok()?;
                let limit = sender.valid_until_ms().min(recipient.valid_until_ms());
                let live = || receiver.time().is_some_and(|now| now < limit);
                let context = receiver.grant.object_context();
                let admission = SealedObjectAdmission {
                    sender: &sender,
                    recipient: &recipient,
                    context: &context,
                };
                let result = authenticate_sealed_object(&self.protocol, manifest, &admission, now)
                    .map_err(|error| match error {
                        EndpointCredentialError::Invalid => Conflict,
                        EndpointCredentialError::NotAdmitted => NotAdmitted,
                    })
                    .and_then(|object| effect(&object, &|| admitted() && live()));
                // A finished publication is reported even if time ran out since.
                (result.is_ok() || live()).then_some(result)
            })
            .flatten();
        match outcome {
            Some(result) => result,
            None => {
                receiver.ledger.clear()?;
                Err(NotAdmitted)
            }
        }
    }
}

fn resolve_credentials<'a>(
    grant: &Grant,
    keys: &'a RecipientKeys,
    time: u64,
) -> Result<
    (
        VerifiedEndpointCredential<'a>,
        VerifiedEndpointCredential<'a>,
    ),
    String,
> {
    credentials_for(
        grant,
        &keys.issuer,
        &keys.sender_credential,
        &keys.recipient_credential,
        time,
        EndpointUse::SealedObject,
    )
}

/// Each own path is absolute, plain and not inside or around any other one.
/// Retained paths are optional in a grant, so an empty one is skipped.
fn are_separate(own: &[&Path], retained: &[&Path]) -> bool {
    own.iter().enumerate().all(|(index, path)| {
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            && own[..index]
                .iter()
                .chain(retained)
                .filter(|other| !other.as_os_str().is_empty())
                .all(|other| !path.starts_with(other) && !other.starts_with(path))
    })
}

#[cfg(test)]
mod tests {
    use std::{future::Future, num::NonZeroU32, pin::Pin, sync::Arc};

    use harw_node_transport::{
        AuthHubSign, ML_DSA_65_PUBLIC_KEY_LEN, NodeIdentity, SignFuture, SignerError,
    };
    use harw_onion::{
        OnionServiceId,
        rotation::{LocatorGeneration, LocatorVersion},
    };
    use harw_protocol::e2ee::{child_info::SealedChildInfo, credential::MESSAGE_PUBLIC_KEY_BYTES};
    use harw_session_remote::endpoint_credentials::{
        ChildInfoTranscriptReference, SealedMessageSigner, SealedRecipientKey,
    };
    use harw_types::{ContentDigest, NodeId};
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// No test opens a connection, so the service key never signs.
    struct NoSigner;

    impl AuthHubSign for NoSigner {
        fn sign_with_key<'a>(&'a self, _: &'a str, _: &'a str, _: Vec<u8>) -> SignFuture<'a> {
            Box::pin(std::future::ready(Err(SignerError::new("unused"))))
        }
    }

    struct Active;

    impl ChildInfoOwner for Active {
        fn is_current(&self, _: &Grant) -> bool {
            true
        }

        fn with_live_attempt<T>(&self, _: &Grant, effect: impl FnOnce() -> T) -> Option<T> {
            Some(effect())
        }

        fn identify(&self, _: &Grant, _: &SealedChildInfo<'_>) -> Option<ContentDigest> {
            None
        }

        fn enqueue(&self, _: &Grant, _: &SealedChildInfo<'_>, _: ContentDigest) -> bool {
            false
        }

        fn has_committed<'a>(
            &'a self,
            _: &'a Grant,
            _: &'a ChildInfoTranscriptReference,
        ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>> {
            Box::pin(std::future::ready(Ok(false)))
        }
    }

    fn identity(name: &str, id: u8) -> TestResult<NodeIdentity> {
        Ok(NodeIdentity {
            node_id: NodeId::try_from_str(name)?,
            public_key: vec![id; ML_DSA_65_PUBLIC_KEY_LEN],
            key_ref: "fixture".into(),
        })
    }

    fn intake() -> TestResult<InternalProbeIntake> {
        let peer = identity("source", 1)?;
        Ok(InternalProbeIntake::new(
            OnionServiceId::new("agent-internal")?,
            LocatorVersion::new(
                LocatorGeneration::FIRST,
                "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443".parse()?,
            ),
            identity("target", 90)?,
            Arc::new(NoSigner),
            &identity("gateway", 91)?,
            [(peer.node_id, peer.public_key)],
            |_, _| true,
        )?)
    }

    fn grant() -> TestResult<Grant> {
        let digest = ContentDigest::of(b"fixture");
        Ok(serde_json::from_value(json!({
            "issuer": "issuer", "issuer_version": 1,
            "deployment": "deployment", "tenant": "tenant", "workspace": "workspace",
            "root": "parent", "context_id": digest,
            "grant_revision": 1, "policy_revision": 1,
            "work_id": "work", "attempt": 1, "owner_epoch": 2,
            "valid_until_ms": u64::MAX,
            "sender": {
                "session": "child", "node": "source",
                "transport_key": digest, "credential": ContentDigest::of(b"child"),
                "signing_version": 1, "recipient_version": 1, "revision": 1,
                "role": {
                    "kind": "runtime", "instance": "worker", "work_id": "work", "attempt": 1
                }
            },
            "recipient": {
                "session": "parent", "node": "target",
                "transport_key": digest, "credential": ContentDigest::of(b"parent"),
                "signing_version": 1, "recipient_version": 1, "revision": 1,
                "role": { "kind": "owner" }
            }
        }))?)
    }

    #[test]
    fn opening_is_refused_without_a_review_and_creates_nothing() -> TestResult {
        let root = tempfile::tempdir()?;
        let staging = root.path().join("staging");
        let result = ObjectRecipient::open(
            &intake()?,
            grant()?,
            &[1; ML_DSA_65_PUBLIC_KEY_LEN],
            RecipientKeys {
                issuer: [1; MESSAGE_PUBLIC_KEY_BYTES],
                sender_credential: Vec::new(),
                recipient_credential: Vec::new(),
                recipient: SealedRecipientKey::from_seed(NonZeroU32::MIN, &[0x42; 32])?,
                signer: SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x23; 32])?,
            },
            Active,
            &staging,
            root.path().join("published"),
        );
        assert_eq!(
            result.err(),
            Some(EndpointCredentialError::NotAdmitted.to_string())
        );
        assert_eq!(std::fs::read_dir(root.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn the_object_context_changes_only_the_operation() -> TestResult {
        let grant = grant()?;
        let (control, object) = (grant.context(), grant.object_context());
        assert_eq!(object.channel, SEALED_OBJECT_CHANNEL);
        assert_eq!(object.operation, SEALED_OBJECT_OPERATION);
        assert_eq!(object.context_id, control.context_id);
        assert!(object.fence == control.fence);
        assert_ne!(object.commitment().ok(), control.commitment().ok());
        Ok(())
    }

    #[test]
    fn object_directories_must_be_separate() {
        let journal = Path::new("/state/journal");
        let separate = |staging: &str, published: &str| {
            are_separate(
                &[Path::new(staging), Path::new(published)],
                &[journal, Path::new("")],
            )
        };
        assert!(separate("/state/staging", "/state/published"));
        for (staging, published) in [
            ("staging", "/state/published"),
            ("/state/staging", "published"),
            ("/state/files", "/state/files"),
            ("/state/files", "/state/files/published"),
            ("/state/files/staging", "/state/files"),
            ("/state/journal/staging", "/state/published"),
            ("/state/staging", "/state/journal"),
            ("/state/staging", "/state/published/../staging"),
        ] {
            assert!(!separate(staging, published), "{staging} {published}");
        }
    }
}
