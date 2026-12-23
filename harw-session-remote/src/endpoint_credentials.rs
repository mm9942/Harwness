//! Verification and offline issuing of the draft endpoint credential protocol.
//! Inputs describing pins and enrollment come from authenticated local policy.

use core::num::NonZeroU32;

use aws_lc_rs::signature::{ML_DSA_65, ParsedPublicKey};
use harw_node_transport::OwnerProcessChannelBinding;
use harw_protocol::e2ee::SealedControlPlane;
use harw_protocol::e2ee::credential::{
    EndpointCredential, EndpointPurposes, EndpointRole, MESSAGE_PUBLIC_KEY_BYTES,
    SignedEndpointCredential,
};
use harw_types::{ContentDigest, NodeId};

#[cfg(all(unix, feature = "onion"))]
mod attempt;
#[cfg(all(unix, feature = "onion"))]
pub use attempt::AttemptEndpoints;

#[cfg(unix)]
mod child_info;
#[cfg(unix)]
mod child_info_outbox;
#[cfg(unix)]
mod child_info_receipt;
#[cfg(unix)]
mod client_visit;
#[cfg(unix)]
mod object;
#[cfg(unix)]
mod replay;
#[cfg(unix)]
mod sealed;

#[cfg(unix)]
pub use child_info::{
    ChildInfoAllocation, ChildInfoDestination, SealedMessageSigner, SignedChildInfo,
    authenticate_child_info, seal_child_info,
};
#[cfg(all(unix, any(feature = "onion", test)))]
pub(crate) use child_info_outbox::PostAcknowledgement;
#[cfg(all(unix, feature = "onion"))]
pub(crate) use child_info_outbox::VerifiedTerminalReceipt;
#[cfg(unix)]
pub use child_info_outbox::{
    SealedChildInfoExternalFloor, SealedChildInfoOutbox, SealedChildInfoOutboxCheckpoint,
    SealedChildInfoOutboxFloor, SealedChildInfoOutboxStatus,
};
#[cfg(unix)]
pub use child_info_receipt::{
    sign_child_info_receipt, sign_committed_child_info_receipt, sign_rejected_child_info_receipt,
};
#[cfg(unix)]
pub use client_visit::{
    ClientVisitDestination, ClientVisitReservation, open_client_visit, seal_client_visit,
};
#[cfg(unix)]
pub use issuing::{AttemptIssue, EndpointIssue, EndpointIssuer};
#[cfg(unix)]
pub use object::{
    AuthenticatedSealedObject, PublishedObject, SealedObject, SealedObjectAdmission,
    SealedObjectAllocation, SealedObjectProtocol, SealedObjectStore, authenticate_sealed_object,
    seal_object,
};
#[cfg(unix)]
pub use replay::{
    ChildInfoEvidence, ChildInfoJournal, ChildInfoJournalReview, ChildInfoRejection,
    ChildInfoTranscriptReference, EndpointApproval, EndpointApprovalPin, EndpointApprovalReview,
    PendingChildInfo, SealedDeliveryCheckpoint, SealedDeliveryError, SealedDeliveryLedger,
    SealedDeliveryStore, SealedQueueStatus,
};
#[cfg(unix)]
pub use sealed::{
    AuthenticatedSealedControl, PreparedSealedControl, SealedControlOpenError,
    SealedControlPlaintext, SealedRecipientKey, authenticate_sealed_control,
    prepare_sealed_control,
};

/// Synchronous signing with one version-pinned message key held elsewhere.
/// Implementations return no detail on failure and never select another version.
#[cfg(unix)]
pub trait SealedMessageKey: Send + Sync {
    fn sign(&self, transcript: &[u8]) -> Option<Vec<u8>>;
}

/// Scope of a pinned endpoint issuer and its admitted records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EndpointScope<'a> {
    pub deployment: &'a str,
    pub tenant: &'a str,
    pub plane: SealedControlPlane,
}

/// Dedicated issuer key for exactly one namespace, version and scope.
pub struct EndpointIssuerPin<'a> {
    issuer: &'a str,
    version: NonZeroU32,
    scope: EndpointScope<'a>,
    public_key: ParsedPublicKey,
    fingerprint: ContentDigest,
}

/// Current expected endpoint from trusted enrollment. The caller must resolve
/// this from current policy, independently of the untrusted signed bytes.
pub struct EndpointEnrollment<'a> {
    pub scope: EndpointScope<'a>,
    pub credential_digest: ContentDigest,
    pub logical_id: &'a str,
    pub node_id: &'a NodeId,
    pub transport_fingerprint: [u8; 32],
    pub role: &'a EndpointRole,
    pub recipient_version: NonZeroU32,
    pub signing_version: NonZeroU32,
    pub enrollment_revision: u64,
    pub policy_revision: u64,
    pub valid_until_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EndpointUse {
    Direct,
    InnerStream,
    SealedControl,
    /// Forwarded agent files. Holds no right to seal control messages.
    SealedObject,
}

impl EndpointUse {
    fn bit(self) -> u8 {
        match self {
            Self::Direct => EndpointPurposes::DIRECT,
            Self::InnerStream => EndpointPurposes::INNER_STREAM,
            Self::SealedControl => EndpointPurposes::SEALED_CONTROL,
            Self::SealedObject => EndpointPurposes::SEALED_OBJECT,
        }
    }

    fn admitted_by(self, purposes: EndpointPurposes) -> bool {
        if self == Self::InnerStream {
            purposes.bits() == EndpointPurposes::INNER_STREAM
        } else {
            purposes.bits() & self.bit() != 0
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EndpointCredentialError {
    #[error("invalid endpoint credential")]
    Invalid,
    #[error("endpoint not admitted")]
    NotAdmitted,
}

/// Result of one point-in-time issuer and enrollment check. Recipient grants,
/// endpoint proof, current revocation and operation replay are separate gates.
pub struct VerifiedEndpointCredential<'a> {
    signed: SignedEndpointCredential<'a>,
    digest: ContentDigest,
    #[cfg(unix)]
    issuer_key: ContentDigest,
    purpose: EndpointUse,
    valid_until_ms: u64,
}

impl<'a> EndpointIssuerPin<'a> {
    /// Load a dedicated issuer public key from independently trusted enrollment.
    pub fn from_public_key(
        scope: EndpointScope<'a>,
        issuer: &'a str,
        version: NonZeroU32,
        key: &[u8; MESSAGE_PUBLIC_KEY_BYTES],
    ) -> Result<Self, EndpointCredentialError> {
        if key.iter().all(|byte| *byte == 0) {
            return Err(EndpointCredentialError::Invalid);
        }
        let public_key =
            ParsedPublicKey::new(&ML_DSA_65, key).map_err(|_| EndpointCredentialError::Invalid)?;
        Ok(Self {
            issuer,
            version,
            scope,
            public_key,
            fingerprint: ContentDigest::of(key),
        })
    }

    /// Verify the issuer signature and the exact credential expected by the
    /// current enrollment, using the destination's clock.
    pub fn verify<'wire>(
        &self,
        bytes: &'wire [u8],
        expected: &EndpointEnrollment<'_>,
        purpose: EndpointUse,
        now_ms: u64,
    ) -> Result<VerifiedEndpointCredential<'wire>, EndpointCredentialError> {
        use EndpointCredentialError::{Invalid, NotAdmitted};
        let signed = SignedEndpointCredential::decode(bytes).map_err(|_| Invalid)?;
        let credential = signed.credential();
        if self.scope != expected.scope
            || credential.issuer != self.issuer
            || credential.issuer_version != u64::from(self.version.get())
            || !enrollment_matches(credential, signed.digest(), expected, purpose, now_ms)
        {
            return Err(NotAdmitted);
        }
        let valid_until_ms = expected.valid_until_ms.min(credential.not_after_ms);
        let message_key = ContentDigest::of(&credential.signing_public_key);
        if message_key == self.fingerprint
            || message_key.as_bytes() == &credential.transport_fingerprint
            || self.fingerprint.as_bytes() == &credential.transport_fingerprint
        {
            return Err(NotAdmitted);
        }
        self.public_key
            .verify_sig(&signed.issuer_signature_transcript(), signed.signature())
            .map_err(|_| Invalid)?;
        Ok(VerifiedEndpointCredential {
            signed,
            digest: expected.credential_digest,
            #[cfg(unix)]
            issuer_key: self.fingerprint,
            purpose,
            valid_until_ms,
        })
    }
}

impl VerifiedEndpointCredential<'_> {
    #[must_use]
    pub fn credential(&self) -> &EndpointCredential {
        self.signed.credential()
    }

    #[must_use]
    pub fn valid_until_ms(&self) -> u64 {
        self.valid_until_ms
    }

    fn current_enrollment(&self, expected: &EndpointEnrollment<'_>, now_ms: u64) -> bool {
        now_ms < self.valid_until_ms
            && enrollment_matches(
                self.credential(),
                self.digest,
                expected,
                self.purpose,
                now_ms,
            )
    }

    /// Recheck the exact trusted enrollment before using direct-channel proof.
    #[must_use]
    pub fn admits_direct(&self, expected: &EndpointEnrollment<'_>, now_ms: u64) -> bool {
        self.purpose == EndpointUse::Direct && self.current_enrollment(expected, now_ms)
    }

    /// A direct peer must also prove this exact node key on a live channel.
    /// Use the witness from the actual request or dial. Recheck enrollment
    /// before granting any effect.
    pub fn check_live_direct(
        &self,
        binding: &OwnerProcessChannelBinding,
        now_ms: u64,
    ) -> Result<(), EndpointCredentialError> {
        let credential = self.credential();
        if self.purpose == EndpointUse::Direct
            && now_ms >= credential.not_before_ms
            && now_ms < self.valid_until_ms
            && binding.peer().node_id.as_str() == credential.node_id.as_str()
            && binding.verified_peer_key_fingerprint() == Some(credential.transport_fingerprint)
        {
            Ok(())
        } else {
            Err(EndpointCredentialError::NotAdmitted)
        }
    }
}

fn enrollment_matches(
    credential: &EndpointCredential,
    digest: ContentDigest,
    expected: &EndpointEnrollment<'_>,
    purpose: EndpointUse,
    now_ms: u64,
) -> bool {
    credential.deployment == expected.scope.deployment
        && credential.tenant == expected.scope.tenant
        && credential.plane == expected.scope.plane
        && credential.logical_id == expected.logical_id
        && credential.node_id == expected.node_id.as_str()
        && credential.transport_fingerprint == expected.transport_fingerprint
        && &credential.role == expected.role
        && credential.recipient_version == u64::from(expected.recipient_version.get())
        && credential.signing_version == u64::from(expected.signing_version.get())
        && credential.enrollment_revision == expected.enrollment_revision
        && credential.policy_revision == expected.policy_revision
        && purpose.admitted_by(credential.purposes)
        && now_ms >= credential.not_before_ms
        && now_ms < expected.valid_until_ms.min(credential.not_after_ms)
        && digest == expected.credential_digest
}

/// Issuing half. It signs only records that it builds itself from typed
/// fields. There is no way to have other bytes signed.
#[cfg(unix)]
mod issuing {
    use core::num::{NonZeroU32, NonZeroU64};

    use aws_lc_rs::signature::{
        KeyPair as _, ML_DSA_65, ML_DSA_65_SIGNING, ParsedPublicKey, PqdsaKeyPair,
    };
    use crypt_guard::pq_hpke::{Kem, RecipientPublicKey};
    use harw_protocol::e2ee::{
        SEALED_CONTROL_SIGNATURE_BYTES, SealedControlPlane,
        credential::{
            EndpointCredential, EndpointPurposes, EndpointRole,
            MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS, MESSAGE_PUBLIC_KEY_BYTES,
            RECIPIENT_PUBLIC_KEY_BYTES, SignedEndpointCredential, issuer_scope_commitment,
        },
    };
    use harw_types::{ContentDigest, NodeId, SessionId, WorkId};

    use super::{EndpointCredentialError, EndpointScope};

    /// Dedicated issuer key for exactly one name, version and scope.
    pub struct EndpointIssuer {
        issuer: String,
        version: NonZeroU32,
        deployment: String,
        tenant: String,
        plane: SealedControlPlane,
        key: PqdsaKeyPair,
        public_key: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    }

    /// Public facts of one endpoint, resolved by the owner's enrollment.
    pub struct EndpointIssue<'a> {
        pub logical_id: &'a str,
        pub node_id: &'a NodeId,
        pub transport_fingerprint: [u8; 32],
        pub role: EndpointRole,
        pub recipient_version: NonZeroU32,
        pub recipient_public_key: &'a [u8],
        pub signing_version: NonZeroU32,
        pub signing_public_key: &'a [u8],
        pub purposes: EndpointPurposes,
        pub not_before_ms: u64,
        pub not_after_ms: u64,
        pub enrollment_revision: NonZeroU64,
        pub policy_revision: NonZeroU64,
        pub serial: NonZeroU64,
    }

    /// Public facts of one leased job attempt and its fresh runtime keys.
    pub struct AttemptIssue<'a> {
        pub child: &'a SessionId,
        pub instance: &'a str,
        pub work_id: &'a WorkId,
        pub attempt: NonZeroU32,
        pub owner_epoch: NonZeroU64,
        pub lease_until_ms: u64,
        pub now_ms: u64,
        pub node_id: &'a NodeId,
        pub transport_fingerprint: [u8; 32],
        pub recipient_version: NonZeroU32,
        pub recipient_public_key: &'a [u8],
        pub signing_version: NonZeroU32,
        pub signing_public_key: &'a [u8],
        pub purposes: EndpointPurposes,
        pub enrollment_revision: NonZeroU64,
        pub policy_revision: NonZeroU64,
        pub serial: NonZeroU64,
    }

    impl EndpointIssuer {
        /// Restore the issuer from its private derivation input. Custody and
        /// zeroization of the input stay with the caller.
        pub fn from_seed(
            scope: EndpointScope<'_>,
            issuer: &str,
            version: NonZeroU32,
            seed: &[u8; 32],
        ) -> Result<Self, EndpointCredentialError> {
            use EndpointCredentialError::Invalid;
            // The issuer name follows the same identifier rules as the scope.
            for name in [scope.deployment, issuer] {
                issuer_scope_commitment(name, scope.tenant, scope.plane).map_err(|_| Invalid)?;
            }
            let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed).map_err(|_| Invalid)?;
            let public_key: [u8; MESSAGE_PUBLIC_KEY_BYTES] =
                key.public_key().as_ref().try_into().map_err(|_| Invalid)?;
            Ok(Self {
                issuer: issuer.to_owned(),
                version,
                deployment: scope.deployment.to_owned(),
                tenant: scope.tenant.to_owned(),
                plane: scope.plane,
                key,
                public_key,
            })
        }

        /// Public verification material for the consumers' issuer pin.
        #[must_use]
        pub fn public_key(&self) -> &[u8; MESSAGE_PUBLIC_KEY_BYTES] {
            &self.public_key
        }

        /// Issue one signed record of bounded lifetime for this exact scope.
        pub fn issue(
            &self,
            request: &EndpointIssue<'_>,
        ) -> Result<Vec<u8>, EndpointCredentialError> {
            use EndpointCredentialError::{Invalid, NotAdmitted};
            let lifetime = request
                .not_after_ms
                .checked_sub(request.not_before_ms)
                .filter(|lifetime| *lifetime != 0)
                .ok_or(Invalid)?;
            let purposes = request.purposes.bits();
            if lifetime > MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS
                || (purposes & EndpointPurposes::INNER_STREAM != 0
                    && purposes != EndpointPurposes::INNER_STREAM)
            {
                return Err(NotAdmitted);
            }
            let signing_public_key: [u8; MESSAGE_PUBLIC_KEY_BYTES] =
                request.signing_public_key.try_into().map_err(|_| Invalid)?;
            let recipient_public_key: [u8; RECIPIENT_PUBLIC_KEY_BYTES] = request
                .recipient_public_key
                .try_into()
                .map_err(|_| Invalid)?;
            ParsedPublicKey::new(&ML_DSA_65, &signing_public_key).map_err(|_| Invalid)?;
            RecipientPublicKey::from_bytes(Kem::MlKem1024P384, &recipient_public_key)
                .map_err(|_| Invalid)?;
            let issuer_key = ContentDigest::of(&self.public_key);
            let message_key = ContentDigest::of(&signing_public_key);
            if message_key == issuer_key
                || message_key.as_bytes() == &request.transport_fingerprint
                || issuer_key.as_bytes() == &request.transport_fingerprint
            {
                return Err(NotAdmitted);
            }
            self.sign(&EndpointCredential {
                issuer: self.issuer.clone(),
                issuer_version: u64::from(self.version.get()),
                deployment: self.deployment.clone(),
                tenant: self.tenant.clone(),
                plane: self.plane,
                logical_id: request.logical_id.to_owned(),
                node_id: request.node_id.as_str().to_owned(),
                transport_fingerprint: request.transport_fingerprint,
                role: request.role.clone(),
                recipient_version: u64::from(request.recipient_version.get()),
                recipient_public_key,
                signing_version: u64::from(request.signing_version.get()),
                signing_public_key,
                purposes: request.purposes,
                not_before_ms: request.not_before_ms,
                not_after_ms: request.not_after_ms,
                enrollment_revision: request.enrollment_revision.get(),
                policy_revision: request.policy_revision.get(),
                serial: request.serial.get(),
            })
        }

        /// Issue the runtime record of one leased attempt. The record ends
        /// with the lease at the latest.
        pub fn issue_for_attempt(
            &self,
            attempt: &AttemptIssue<'_>,
        ) -> Result<Vec<u8>, EndpointCredentialError> {
            if self.plane != SealedControlPlane::AgentInternal
                || attempt.lease_until_ms <= attempt.now_ms
            {
                return Err(EndpointCredentialError::NotAdmitted);
            }
            self.issue(&EndpointIssue {
                logical_id: attempt.child.as_str(),
                node_id: attempt.node_id,
                transport_fingerprint: attempt.transport_fingerprint,
                role: EndpointRole::Runtime {
                    instance: attempt.instance.to_owned(),
                    work_id: attempt.work_id.as_str().to_owned(),
                    attempt: attempt.attempt.get(),
                    owner_epoch: attempt.owner_epoch.get(),
                },
                recipient_version: attempt.recipient_version,
                recipient_public_key: attempt.recipient_public_key,
                signing_version: attempt.signing_version,
                signing_public_key: attempt.signing_public_key,
                purposes: attempt.purposes,
                not_before_ms: attempt.now_ms,
                not_after_ms: attempt.lease_until_ms.min(
                    attempt
                        .now_ms
                        .saturating_add(MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS),
                ),
                enrollment_revision: attempt.enrollment_revision,
                policy_revision: attempt.policy_revision,
                serial: attempt.serial,
            })
        }

        /// Sign, encode and check the finished record like a reader would.
        fn sign(
            &self,
            credential: &EndpointCredential,
        ) -> Result<Vec<u8>, EndpointCredentialError> {
            use EndpointCredentialError::Invalid;
            let transcript = credential
                .issuer_signature_transcript()
                .map_err(|_| Invalid)?;
            let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
            if self
                .key
                .sign(&transcript, &mut signature)
                .map_err(|_| Invalid)?
                != signature.len()
            {
                return Err(Invalid);
            }
            let record =
                SignedEndpointCredential::encode(credential, &signature).map_err(|_| Invalid)?;
            let signed = SignedEndpointCredential::decode(&record).map_err(|_| Invalid)?;
            if signed.credential() != credential {
                return Err(Invalid);
            }
            ParsedPublicKey::new(&ML_DSA_65, &self.public_key)
                .map_err(|_| Invalid)?
                .verify_sig(&signed.issuer_signature_transcript(), signed.signature())
                .map_err(|_| Invalid)?;
            Ok(record)
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(unix, feature = "onion"))]
    mod direct_proofs;

    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_protocol::e2ee::{
        SEALED_CONTROL_SIGNATURE_BYTES, credential::RECIPIENT_PUBLIC_KEY_BYTES,
    };

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn signed_record(
        issuer: &PqdsaKeyPair,
        credential: &EndpointCredential,
    ) -> TestResult<Vec<u8>> {
        let body = credential
            .issuer_signature_transcript()
            .map_err(|_| "credential shape")?;
        let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
        assert_eq!(issuer.sign(&body, &mut signature)?, signature.len());
        Ok(
            SignedEndpointCredential::encode(credential, &signature)
                .map_err(|_| "signed record")?,
        )
    }

    fn example() -> TestResult<EndpointCredential> {
        let message_key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x22; 32])?;
        let mut recipient_public_key = [0x33; RECIPIENT_PUBLIC_KEY_BYTES];
        recipient_public_key[RECIPIENT_PUBLIC_KEY_BYTES - 97] = 4;
        Ok(EndpointCredential {
            issuer: "credential-issuer".into(),
            issuer_version: 1,
            deployment: "deployment".into(),
            tenant: "tenant".into(),
            plane: SealedControlPlane::Client,
            logical_id: "owner".into(),
            node_id: "owner-node".into(),
            transport_fingerprint: [0x44; 32],
            role: EndpointRole::Owner { epoch: 5 },
            recipient_version: 1,
            recipient_public_key,
            signing_version: 1,
            signing_public_key: message_key.public_key().as_ref().try_into()?,
            purposes: EndpointPurposes::from_bits(EndpointPurposes::DIRECT)
                .map_err(|_| "purpose bits")?,
            not_before_ms: 100,
            not_after_ms: 200,
            enrollment_revision: 10,
            policy_revision: 20,
            serial: 30,
        })
    }

    #[cfg(unix)]
    fn sealed_enrollment<'a>(
        credential: &'a EndpointCredential,
        node_id: &'a NodeId,
        bytes: &[u8],
    ) -> EndpointEnrollment<'a> {
        EndpointEnrollment {
            scope: EndpointScope {
                deployment: &credential.deployment,
                tenant: &credential.tenant,
                plane: credential.plane,
            },
            credential_digest: ContentDigest::of(bytes),
            logical_id: &credential.logical_id,
            node_id,
            transport_fingerprint: credential.transport_fingerprint,
            role: &credential.role,
            recipient_version: NonZeroU32::MIN,
            signing_version: NonZeroU32::MIN,
            enrollment_revision: credential.enrollment_revision,
            policy_revision: credential.policy_revision,
            valid_until_ms: 175,
        }
    }

    #[cfg(unix)]
    #[test]
    fn signed_child_info_restores_original_ciphertext_for_the_same_lineage() -> TestResult {
        use core::num::NonZeroU64;
        use crypt_guard::pq_hpke::{Kem, derive_recipient_key_pair};
        use harw_protocol::e2ee::{
            child_info::{SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION, SealedChildInfo},
            context::{ControlFence, SealedControlContext},
            receipt::SealedChildInfoOutcome,
        };
        use harw_types::SessionId;

        let issuer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x11; 32])?;
        let mut source = example()?;
        let mut target = example()?;
        let child = SessionId::new();
        let parent = SessionId::new();
        let epoch = NonZeroU64::new(5).ok_or("owner epoch")?;
        let purposes =
            EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL).map_err(|_| "purpose")?;
        source.logical_id = child.as_str().to_owned();
        source.node_id = "child-node".into();
        source.transport_fingerprint = [0x45; 32];
        source.plane = SealedControlPlane::AgentInternal;
        source.role = EndpointRole::Runtime {
            instance: "child-runtime".into(),
            work_id: "work".into(),
            attempt: 1,
            owner_epoch: epoch.get(),
        };
        source.purposes = purposes;
        target.logical_id = parent.as_str().to_owned();
        target.plane = source.plane;
        target.purposes = purposes;
        let recipient_signer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x23; 32])?;
        target.signing_public_key = recipient_signer.public_key().as_ref().try_into()?;
        let recipient_pair = derive_recipient_key_pair(Kem::MlKem1024P384, &[0x42; 32])?;
        target.recipient_public_key = recipient_pair.public_key().as_bytes().try_into()?;
        let recipient_key = SealedRecipientKey::from_key_pair(NonZeroU32::MIN, recipient_pair)?;
        let source_node = NodeId::try_from_str(&source.node_id)?;
        let target_node = NodeId::try_from_str(&target.node_id)?;
        let source_wire = signed_record(&issuer, &source)?;
        let target_wire = signed_record(&issuer, &target)?;
        let source_expected = sealed_enrollment(&source, &source_node, &source_wire);
        let target_expected = sealed_enrollment(&target, &target_node, &target_wire);
        let pin = EndpointIssuerPin::from_public_key(
            source_expected.scope,
            &source.issuer,
            NonZeroU32::MIN,
            issuer.public_key().as_ref().try_into()?,
        )?;
        let sender = pin.verify(
            &source_wire,
            &source_expected,
            EndpointUse::SealedControl,
            120,
        )?;
        let recipient = pin.verify(
            &target_wire,
            &target_expected,
            EndpointUse::SealedControl,
            120,
        )?;
        let context = SealedControlContext {
            context_id: [0x70; 32],
            plane: source.plane,
            deployment: &source.deployment,
            tenant: &source.tenant,
            workspace: "workspace",
            channel: SEALED_CHILD_INFO_CHANNEL,
            operation: SEALED_CHILD_INFO_OPERATION,
            sender_credential: source_expected.credential_digest,
            recipient_credential: target_expected.credential_digest,
            sender_signing_version: NonZeroU32::MIN,
            recipient_kem_version: NonZeroU32::MIN,
            grant_revision: NonZeroU64::MIN,
            policy_revision: NonZeroU64::new(20).ok_or("policy revision")?,
            fence: ControlFence::Work {
                work_id: "work",
                attempt: NonZeroU32::MIN,
                owner_epoch: epoch,
            },
        };
        let mut destination = ChildInfoDestination {
            child: &child,
            parent: &parent,
            sender: &sender,
            recipient: &recipient,
            context: &context,
        };
        let make_allocation = || ChildInfoAllocation {
            message_id: [0x99; 16],
            sequence: 0,
            issued_at_ms: 115,
            expires_at_ms: 160,
        };
        let info = SealedChildInfo::new([0x88; 16], "progress").map_err(|_| "child info")?;
        let wrong_key = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x33; 32])?;
        assert!(seal_child_info(&destination, make_allocation(), &wrong_key, &info, 120).is_err());
        let signer = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x22; 32])?;
        let sealed = seal_child_info(&destination, make_allocation(), &signer, &info, 120)?;
        let wire = sealed.ciphertext();
        let restored = SignedChildInfo::from_admitted_ciphertext(wire.clone(), &destination, 121)?;
        assert_eq!(restored.ciphertext(), wire);
        assert!(
            SignedChildInfo::from_admitted_ciphertext(wire.clone(), &destination, 160).is_err()
        );
        let root = tempfile::tempdir()?;
        let ledger = SealedDeliveryLedger::provision(
            &root.path().join("journal"),
            &root.path().join("floor"),
            context.commitment().map_err(|_| "context")?,
        )?;
        let opened = authenticate_child_info(wire, &destination, 121)?.open(
            &recipient_key,
            121,
            || true,
            &ledger,
        )?;
        let opened = SealedChildInfo::decode(opened.as_bytes()).map_err(|_| "opened child info")?;
        assert_eq!(opened.text(), "progress");
        assert_eq!(
            opened
                .delivery_id(&child, &parent)
                .map_err(|_| "opened operation ID")?,
            info.delivery_id(&child, &parent)
                .map_err(|_| "producer operation ID")?,
        );
        let item = info
            .delivery_id(&child, &parent)
            .map_err(|_| "child info delivery ID")?;
        let result_digest = ContentDigest::of(b"canonical recipient background result");
        assert!(ledger.child_info_reference(wire, 121)?.is_none());
        ledger.record_child_info_reference(wire, item.clone(), result_digest, 121, 175)?;
        assert!(ledger.record_child_info_rejection(wire, 121, 175).is_err());
        assert!(
            ledger
                .record_child_info_reference(
                    wire,
                    item.clone(),
                    ContentDigest::of(b"changed result"),
                    121,
                    175,
                )
                .is_err()
        );
        drop(ledger);
        let ledger = SealedDeliveryLedger::reopen(
            &root.path().join("journal"),
            &root.path().join("floor"),
            context.commitment().map_err(|_| "context")?,
        )?;
        let reference = ledger
            .child_info_reference(wire, 121)?
            .ok_or("receiver reference")?;
        assert_eq!(reference.item, item);
        assert_eq!(reference.result_digest, result_digest);
        let archive_signer = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x23; 32])?;
        let confirmed = ChildInfoEvidence::Transcript(reference.clone());
        let proof = ledger.retained_child_info_receipt(
            wire,
            &confirmed,
            &destination,
            &archive_signer,
            121,
        )?;
        ledger.retire_child_info_ciphertext(&reference, 121)?;
        assert!(
            ledger
                .retained_child_info_receipt(wire, &confirmed, &destination, &wrong_key, 121,)
                .is_err()
        );
        let mut unrelated = reference.clone();
        unrelated.result_digest = ContentDigest::of(b"changed result");
        assert!(
            ledger
                .retained_child_info_receipt(
                    wire,
                    &ChildInfoEvidence::Transcript(unrelated),
                    &destination,
                    &archive_signer,
                    121,
                )
                .is_err()
        );
        assert_eq!(
            child_info_receipt::verify_child_info_receipt(&proof, wire, &destination, 162)?,
            SealedChildInfoOutcome::Consumed
        );
        assert!(sign_committed_child_info_receipt(
            wire, &reference, &destination, &archive_signer, 175,
        ).is_err());
        assert!(ledger.child_info_reference(wire, 175)?.is_none());
        let mut changed_wire = wire.to_vec();
        let last = changed_wire.last_mut().ok_or("ciphertext")?;
        *last ^= 1;
        assert!(ledger.child_info_reference(&changed_wire, 161)?.is_none());
        let outbox_dir = root.path().join("sender-outbox");
        let outbox_floor = root.path().join("sender-floor");
        let scope = context.commitment().map_err(|_| "context")?;
        let outbox = std::sync::Arc::new(SealedChildInfoOutbox::provision(
            &outbox_dir,
            &outbox_floor,
            scope,
        )?);
        let initial_state = std::fs::read(outbox_dir.join("child-info-outbox-v1.json"))?;
        outbox.stage(&destination, &signer, &info, [0x89; 16], 116, 119)?;
        assert_eq!(
            outbox.status_after_unsent_expiry(118)?,
            SealedChildInfoOutboxStatus::Ready
        );
        assert_eq!(
            outbox.status_after_unsent_expiry(119)?,
            SealedChildInfoOutboxStatus::Empty
        );
        outbox.stage(&destination, &signer, &info, [0x90; 16], 120, 160)?;
        let pending = outbox.ready_frame()?;
        let delivery = SealedChildInfo::delivery_id_for(&child, &parent, [0x88; 16])
            .map_err(|_| "domain delivery")?;
        let wrong_delivery = SealedChildInfo::delivery_id_for(&child, &parent, [0x89; 16])
            .map_err(|_| "other operation")?;
        assert_eq!(outbox.ready_message_for(&delivery, None)?, [0x90; 16]);
        assert!(
            outbox
                .ready_message_for(&wrong_delivery, Some([0x90; 16]))
                .is_err()
        );
        let recovered = SealedChildInfoOutbox::reopen(&outbox_dir, &outbox_floor, scope)?;
        assert_eq!(recovered.ready_message_for(&delivery, None)?, [0x90; 16]);
        assert_eq!(recovered.ready_frame()?, pending);
        drop(recovered);
        assert_eq!(outbox.ready_message_id()?, [0x90; 16]);
        assert_eq!(
            harw_protocol::e2ee::SealedControlFrame::decode(&pending)
                .map_err(|_| "first outbox frame")?
                .header()
                .sequence,
            0
        );
        let submission = outbox.begin(ContentDigest::of(&pending))?;
        assert_eq!(outbox.status()?, SealedChildInfoOutboxStatus::Uncertain);
        assert!(outbox.begin(ContentDigest::of(&pending)).is_err());
        submission.before_send()?;
        assert_eq!(outbox.ready_frame()?, pending);
        assert_eq!(outbox.ready_message_id()?, [0x90; 16]);
        outbox
            .begin(ContentDigest::of(&pending))?
            .acknowledge_if(super::PostAcknowledgement::InboxAccepted, || true)?;
        assert_eq!(outbox.status()?, SealedChildInfoOutboxStatus::Empty);
        outbox.stage(&destination, &signer, &info, [0x91; 16], 121, 160)?;
        assert_eq!(outbox.ready_message_for(&delivery, None)?, [0x91; 16]);
        let next = outbox.ready_frame()?;
        let next_frame =
            harw_protocol::e2ee::SealedControlFrame::decode(&next).map_err(|_| "outbox frame")?;
        assert_eq!(next_frame.header().sequence, 1);
        let deposited = outbox.begin(ContentDigest::of(&next))?;
        let journal = outbox_dir.join("child-info-outbox-v1.json");
        let before_custody = std::fs::read(&journal)?;
        deposited.acknowledge_if(super::PostAcknowledgement::BrokerCustody, || true)?;
        assert_eq!(std::fs::read(&journal)?, before_custody);
        assert!(outbox.begin(ContentDigest::of(&next)).is_err());
        assert_eq!(outbox.status()?, SealedChildInfoOutboxStatus::Uncertain);
        assert!(outbox.last_reconciled_receipt()?.is_none());
        drop(outbox);
        let reopened = SealedChildInfoOutbox::reopen(&outbox_dir, &outbox_floor, scope)?;
        assert_eq!(reopened.status()?, SealedChildInfoOutboxStatus::Uncertain);
        assert_eq!(
            reopened.status_after_unsent_expiry(161)?,
            SealedChildInfoOutboxStatus::Uncertain
        );
        assert!(reopened.ready_frame().is_err());
        assert_eq!(
            reopened.ready_message_id(),
            Err(SealedDeliveryError::Uncertain)
        );
        assert_eq!(
            reopened.ready_message_for(&delivery, None),
            Err(SealedDeliveryError::Uncertain)
        );
        assert!(reopened.discard_expired_unsent(161).is_err());
        let recipient_signer = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x23; 32])?;
        let next_authenticated = authenticate_child_info(&next, &destination, 122)?;
        assert!(
            sign_child_info_receipt(
                &next_authenticated,
                &destination,
                &signer,
                SealedChildInfoOutcome::Consumed,
                162,
            )
            .is_err()
        );
        assert!(ledger.record_child_info_rejection(&next, 122, 175).is_err());
        next_authenticated.open(&recipient_key, 122, || true, &ledger)?;
        ledger.record_child_info_rejection(&next, 122, 175)?;
        assert!(
            ledger
                .record_child_info_reference(&next, item, result_digest, 122, 175)
                .is_err()
        );
        drop(ledger);
        let ledger = SealedDeliveryLedger::reopen(
            &root.path().join("journal"),
            &root.path().join("floor"),
            scope,
        )?;
        let Some(ChildInfoEvidence::Rejected(rejection)) =
            ledger.child_info_evidence(&next, 162)?
        else {
            return Err("missing reopened rejection".into());
        };
        assert!(ledger.child_info_evidence(&next, 175)?.is_none());
        assert!(
            sign_rejected_child_info_receipt(
                wire,
                &rejection,
                &destination,
                &recipient_signer,
                162,
            )
            .is_err()
        );
        // The second reservation advanced the floor. The original signed
        // reply remains authoritative through that advance and slot retirement.
        assert_eq!(
            ledger.retained_child_info_receipt(
                wire,
                &confirmed,
                &destination,
                &recipient_signer,
                162,
            )?,
            proof
        );
        let rejected = ChildInfoEvidence::Rejected(rejection);
        let receipt = ledger.retained_child_info_receipt(
            &next,
            &rejected,
            &destination,
            &recipient_signer,
            162,
        )?;
        drop(ledger);
        let mount = || {
            SealedDeliveryLedger::reopen(
                &root.path().join("journal"),
                &root.path().join("floor"),
                scope,
            )
        };
        let ledger = mount()?;
        let replay = |frame: &[u8], evidence: &ChildInfoEvidence, now| {
            ledger.retained_child_info_receipt(
                frame,
                evidence,
                &destination,
                &recipient_signer,
                now,
            )
        };
        assert_eq!(replay(wire, &confirmed, 163)?, proof);
        assert_eq!(replay(&next, &rejected, 164)?, receipt);
        assert!(replay(&next, &confirmed, 164).is_err());
        assert!(replay(&changed_wire, &confirmed, 164).is_err());
        assert!(replay(wire, &confirmed, 161).is_err());
        assert!(replay(&next, &rejected, 175).is_err());
        assert!(replay(wire, &confirmed, 175).is_err());
        // A missing active set or a rollback to the older set must never
        // silently issue a replacement signature, even to a mounted handle.
        let floor = root.path().join("floor");
        let active = floor.join("child-info-receipts-b-v1.json");
        let prior = floor.join("child-info-receipts-a-v1.json");
        let original = std::fs::read(&active)?;
        std::fs::write(&active, std::fs::read(&prior)?)?;
        assert!(mount().is_err());
        assert!(replay(wire, &confirmed, 164).is_err());
        std::fs::remove_file(&active)?;
        assert!(mount().is_err());
        assert!(replay(&next, &rejected, 164).is_err());
        assert!(!active.exists());
        {
            use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(active)?;
            file.write_all(&original)?;
            file.sync_all()?;
        }
        assert_eq!(replay(wire, &confirmed, 164)?, proof);
        assert_eq!(replay(&next, &rejected, 164)?, receipt);
        drop(ledger);
        let other_authenticated = authenticate_child_info(&pending, &destination, 122)?;
        let other_receipt = sign_child_info_receipt(
            &other_authenticated,
            &destination,
            &recipient_signer,
            SealedChildInfoOutcome::Consumed,
            162,
        )?;
        assert!(
            reopened
                .reconcile_terminal_receipt(&other_receipt, &destination, 165, || true)
                .is_err()
        );
        assert!(
            reopened
                .reconcile_terminal_receipt(&receipt, &destination, 165, || false)
                .is_err()
        );
        let mut tampered = receipt.clone();
        tampered[4] = 1;
        assert!(
            reopened
                .reconcile_terminal_receipt(&tampered, &destination, 165, || true)
                .is_err()
        );
        assert_eq!(
            reopened.reconcile_terminal_receipt(&receipt, &destination, 165, || true)?,
            SealedChildInfoOutcome::RejectedAfterReservation
        );
        assert_eq!(reopened.status()?, SealedChildInfoOutboxStatus::Empty);
        assert_eq!(reopened.last_reconciled_receipt()?, Some(receipt));
        let reopened = std::sync::Arc::new(reopened);
        // The independently pinned enrollment ends at 175, ahead of the
        // credential's own deadline. A refused frame must not spend sequence 2.
        assert_eq!(
            reopened.stage(&destination, &signer, &info, [0x92; 16], 166, 180),
            Err(SealedDeliveryError::NotAdmitted)
        );
        assert_eq!(reopened.status()?, SealedChildInfoOutboxStatus::Empty);
        reopened.stage(&destination, &signer, &info, [0x92; 16], 166, 175)?;
        let final_frame = reopened.ready_frame()?;
        let frame = harw_protocol::e2ee::SealedControlFrame::decode(&final_frame)
            .map_err(|_| "post-reconciliation sequence")?;
        assert_eq!(frame.header().sequence, 2);
        let interrupted = reopened.begin(ContentDigest::of(&final_frame))?;
        assert_eq!(
            interrupted.acknowledge_if(super::PostAcknowledgement::InboxAccepted, || false),
            Err(SealedDeliveryError::Uncertain)
        );
        assert_eq!(reopened.status()?, SealedChildInfoOutboxStatus::Uncertain);
        std::fs::write(outbox_dir.join("child-info-outbox-v1.json"), initial_state)?;
        assert!(SealedChildInfoOutbox::reopen(&outbox_dir, &outbox_floor, scope).is_err());
        assert!(
            SealedChildInfoOutbox::reconcile_interrupted(&outbox_dir, &outbox_floor, scope)
                .is_err()
        );

        let wrong_parent = SessionId::new();
        destination.parent = &wrong_parent;
        assert!(
            SignedChildInfo::from_admitted_ciphertext(wire.clone(), &destination, 122).is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn authenticates_the_selected_sender_ciphertext_and_admitted_context() -> TestResult {
        use core::cell::Cell;
        use core::num::NonZeroU64;
        use crypt_guard::pq_hpke::{Kem, derive_recipient_key_pair};
        use harw_protocol::e2ee::{
            SEALED_CONTROL_HEADER_BYTES, SealedControlFrame, SealedControlHeader,
            context::{ControlFence, SealedControlContext},
            sealed_control_signature_transcript,
        };
        let issuer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x11; 32])?;
        let signer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x22; 32])?;
        let recipient_signer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x23; 32])?;
        let recipient_pair = derive_recipient_key_pair(Kem::MlKem1024P384, &[0x42; 32])?;
        let mut target = example()?;
        target.purposes =
            EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL).map_err(|_| "purpose")?;
        target.signing_public_key = recipient_signer.public_key().as_ref().try_into()?;
        target.recipient_public_key = recipient_pair.public_key().as_bytes().try_into()?;
        let key = SealedRecipientKey::from_key_pair(NonZeroU32::MIN, recipient_pair)?;
        let mut source = example()?;
        source.purposes = target.purposes;
        source.node_id = "device-node".into();
        source.logical_id = "device".into();
        source.role = EndpointRole::Device;
        source.transport_fingerprint = [0x45; 32];
        let source_node = NodeId::try_from_str(&source.node_id)?;
        let target_node = NodeId::try_from_str(&target.node_id)?;
        let source_bytes = signed_record(&issuer, &source)?;
        let target_bytes = signed_record(&issuer, &target)?;
        let source_enrollment = sealed_enrollment(&source, &source_node, &source_bytes);
        let target_enrollment = sealed_enrollment(&target, &target_node, &target_bytes);
        let pin = EndpointIssuerPin::from_public_key(
            source_enrollment.scope,
            "credential-issuer",
            NonZeroU32::MIN,
            issuer.public_key().as_ref().try_into()?,
        )?;
        let sender = pin.verify(
            &source_bytes,
            &source_enrollment,
            EndpointUse::SealedControl,
            120,
        )?;
        let recipient = pin.verify(
            &target_bytes,
            &target_enrollment,
            EndpointUse::SealedControl,
            120,
        )?;
        let mut context = SealedControlContext {
            context_id: [0x70; 32],
            plane: source.plane,
            deployment: &source.deployment,
            tenant: &source.tenant,
            workspace: "workspace",
            channel: "control",
            operation: "approved-action",
            sender_credential: source_enrollment.credential_digest,
            recipient_credential: target_enrollment.credential_digest,
            sender_signing_version: NonZeroU32::MIN,
            recipient_kem_version: NonZeroU32::MIN,
            grant_revision: NonZeroU64::MIN,
            policy_revision: NonZeroU64::new(20).ok_or("policy revision")?,
            fence: ControlFence::Owner(NonZeroU64::new(5).ok_or("owner epoch")?),
        };
        let header = SealedControlHeader {
            plane: context.plane,
            sender_credential: *context.sender_credential.as_bytes(),
            recipient_credential: *context.recipient_credential.as_bytes(),
            context_commitment: *context.commitment().map_err(|_| "context")?.as_bytes(),
            message_id: [0x99; 16],
            issued_at_ms: 110,
            expires_at_ms: 160,
            sequence: 0,
            envelope_len: 0,
        };
        let prepared =
            prepare_sealed_control(header, &sender, &recipient, &context, 120, b"secret")?;
        let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
        assert_eq!(
            signer.sign(&prepared.signature_transcript()?, &mut signature)?,
            signature.len()
        );
        let mut bytes = prepared.finish(&signature)?;
        let parent = tempfile::tempdir()?;
        let scope = context.commitment().map_err(|_| "context")?;
        let paths = |name: &str| {
            (
                parent.path().join(format!("{name}-journal")),
                parent.path().join(format!("{name}-floor")),
            )
        };
        let store = |name: &str| {
            let (journal, floor) = paths(name);
            SealedDeliveryLedger::provision(&journal, &floor, scope)
        };
        let first = store("first")?;
        let authenticated =
            authenticate_sealed_control(&bytes, &sender, &recipient, &context, 120)?;
        let plaintext = authenticated.open(&key, 120, || true, &first)?;
        assert_eq!(plaintext.as_bytes(), b"secret");
        drop(first);
        let (journal, floor) = paths("first");
        let reopened = SealedDeliveryLedger::reopen(&journal, &floor, scope)?;
        let authenticated =
            authenticate_sealed_control(&bytes, &sender, &recipient, &context, 120)?;
        assert_eq!(
            authenticated
                .open_with_reservation(&key, 120, || true, &reopened)
                .err(),
            Some(SealedControlOpenError::ReservationUnavailable(
                SealedDeliveryError::Duplicate
            )),
        );

        let still_granted = Cell::new(true);
        let authenticated =
            authenticate_sealed_control(&bytes, &sender, &recipient, &context, 120)?;
        assert_eq!(
            authenticated
                .open_with_reservation(
                    &key,
                    120,
                    || still_granted.replace(false),
                    &store("revoked")?,
                )
                .err(),
            Some(SealedControlOpenError::RejectedAfterReservation(
                EndpointCredentialError::NotAdmitted
            )),
        );

        let wrong_version = SealedRecipientKey::from_key_pair(
            NonZeroU32::new(2).ok_or("version")?,
            derive_recipient_key_pair(Kem::MlKem1024P384, &[0x42; 32])?,
        )?;
        let authenticated =
            authenticate_sealed_control(&bytes, &sender, &recipient, &context, 120)?;
        assert_eq!(
            authenticated
                .open(&wrong_version, 120, || true, &store("wrong-key")?,)
                .err(),
            Some(EndpointCredentialError::NotAdmitted),
        );

        // A valid new sender signature cannot rebind the original HPKE AAD.
        let frame = SealedControlFrame::decode(&bytes).map_err(|_| "frame")?;
        let mut changed_header = frame.header().clone();
        changed_header.message_id[0] ^= 1;
        let transcript = sealed_control_signature_transcript(&changed_header, frame.envelope())
            .map_err(|_| "transcript")?;
        assert_eq!(signer.sign(&transcript, &mut signature)?, signature.len());
        let changed = SealedControlFrame::encode(&changed_header, frame.envelope(), &signature)
            .map_err(|_| "frame")?;
        let authenticated =
            authenticate_sealed_control(&changed, &sender, &recipient, &context, 120)?;
        assert_eq!(
            authenticated
                .open_with_reservation(&key, 120, || true, &store("wrong-aad")?)
                .err(),
            Some(SealedControlOpenError::RejectedAfterReservation(
                EndpointCredentialError::Invalid
            )),
        );

        assert!(authenticate_sealed_control(&bytes, &recipient, &sender, &context, 120).is_err());
        assert!(authenticate_sealed_control(&bytes, &sender, &recipient, &context, 160).is_err());
        context.workspace = "another-workspace";
        assert!(authenticate_sealed_control(&bytes, &sender, &recipient, &context, 120).is_err());
        context.workspace = "workspace";
        bytes[SEALED_CONTROL_HEADER_BYTES] ^= 1;
        assert_eq!(
            authenticate_sealed_control(&bytes, &sender, &recipient, &context, 120).err(),
            Some(EndpointCredentialError::Invalid),
        );
        Ok(())
    }

    #[cfg(unix)]
    struct IssueFixture {
        issuer: EndpointIssuer,
        node: NodeId,
        child: harw_types::SessionId,
        work: harw_types::WorkId,
        signing: Vec<u8>,
        recipient: Vec<u8>,
        purposes: EndpointPurposes,
    }

    #[cfg(unix)]
    impl IssueFixture {
        fn new(plane: SealedControlPlane) -> TestResult<Self> {
            let scope = EndpointScope {
                deployment: "deployment",
                tenant: "tenant",
                plane,
            };
            Ok(Self {
                issuer: EndpointIssuer::from_seed(
                    scope,
                    "credential-issuer",
                    NonZeroU32::MIN,
                    &[0x11; 32],
                )?,
                node: NodeId::try_from_str("runtime-node")?,
                child: harw_types::SessionId::new(),
                work: harw_types::WorkId::try_from_str("work")?,
                signing: SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x22; 32])?
                    .public_key()
                    .to_vec(),
                recipient: SealedRecipientKey::from_seed(NonZeroU32::MIN, &[0x42; 32])?
                    .public_key()
                    .to_vec(),
                purposes: EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL)
                    .map_err(|_| "purpose")?,
            })
        }

        fn endpoint(&self) -> EndpointIssue<'_> {
            EndpointIssue {
                logical_id: self.child.as_str(),
                node_id: &self.node,
                transport_fingerprint: [0x44; 32],
                role: EndpointRole::Owner { epoch: 5 },
                recipient_version: NonZeroU32::MIN,
                recipient_public_key: &self.recipient,
                signing_version: NonZeroU32::MIN,
                signing_public_key: &self.signing,
                purposes: self.purposes,
                not_before_ms: 100,
                not_after_ms: 200,
                enrollment_revision: core::num::NonZeroU64::MIN,
                policy_revision: core::num::NonZeroU64::MIN,
                serial: core::num::NonZeroU64::MIN,
            }
        }

        fn attempt(&self, lease_until_ms: u64) -> AttemptIssue<'_> {
            AttemptIssue {
                child: &self.child,
                instance: "instance",
                work_id: &self.work,
                attempt: NonZeroU32::MIN,
                owner_epoch: core::num::NonZeroU64::MIN,
                lease_until_ms,
                now_ms: 100,
                node_id: &self.node,
                transport_fingerprint: [0x44; 32],
                recipient_version: NonZeroU32::MIN,
                recipient_public_key: &self.recipient,
                signing_version: NonZeroU32::MIN,
                signing_public_key: &self.signing,
                purposes: self.purposes,
                enrollment_revision: core::num::NonZeroU64::MIN,
                policy_revision: core::num::NonZeroU64::MIN,
                serial: core::num::NonZeroU64::MIN,
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn issued_records_verify_and_never_outlive_the_attempt_lease() -> TestResult {
        use harw_protocol::e2ee::credential::MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS;

        let fixture = IssueFixture::new(SealedControlPlane::AgentInternal)?;
        let verify = |record: &[u8]| -> TestResult<EndpointCredential> {
            let credential = SignedEndpointCredential::decode(record)
                .map_err(|_| "issued record")?
                .credential()
                .clone();
            let expected = sealed_enrollment(&credential, &fixture.node, record);
            let pin = EndpointIssuerPin::from_public_key(
                expected.scope,
                "credential-issuer",
                NonZeroU32::MIN,
                fixture.issuer.public_key(),
            )?;
            pin.verify(record, &expected, EndpointUse::SealedControl, 120)?;
            assert!(
                pin.verify(record, &expected, EndpointUse::Direct, 120)
                    .is_err()
            );
            Ok(credential)
        };
        verify(&fixture.issuer.issue(&fixture.endpoint())?)?;

        let attempt = verify(&fixture.issuer.issue_for_attempt(&fixture.attempt(190))?)?;
        assert_eq!((attempt.not_before_ms, attempt.not_after_ms), (100, 190));
        assert_eq!(attempt.logical_id, fixture.child.as_str());
        assert!(matches!(
            &attempt.role,
            EndpointRole::Runtime { work_id, attempt: 1, owner_epoch: 1, .. } if work_id == "work"
        ));
        let long = verify(
            &fixture
                .issuer
                .issue_for_attempt(&fixture.attempt(u64::MAX))?,
        )?;
        assert_eq!(long.not_after_ms, 100 + MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn issuing_refuses_expired_overlong_shared_and_malformed_inputs() -> TestResult {
        use EndpointCredentialError::{Invalid, NotAdmitted};
        use harw_protocol::e2ee::credential::MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS;

        let fixture = IssueFixture::new(SealedControlPlane::AgentInternal)?;
        let issuer = &fixture.issuer;
        for lease in [0, 99, 100] {
            assert_eq!(
                issuer.issue_for_attempt(&fixture.attempt(lease)),
                Err(NotAdmitted)
            );
        }
        let client = IssueFixture::new(SealedControlPlane::Client)?;
        assert_eq!(
            client.issuer.issue_for_attempt(&client.attempt(190)),
            Err(NotAdmitted)
        );

        let refused = |change: &dyn Fn(&mut EndpointIssue<'_>)| {
            let mut request = fixture.endpoint();
            change(&mut request);
            issuer.issue(&request).err()
        };
        assert_eq!(
            refused(&|request| {
                request.not_after_ms = 101 + MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS;
            }),
            Some(NotAdmitted)
        );
        assert_eq!(
            refused(&|request| request.not_after_ms = request.not_before_ms),
            Some(Invalid)
        );
        assert_eq!(
            refused(&|request| {
                request.transport_fingerprint =
                    *ContentDigest::of(request.signing_public_key).as_bytes();
            }),
            Some(NotAdmitted)
        );
        assert_eq!(
            refused(&|request| {
                request.transport_fingerprint =
                    *ContentDigest::of(fixture.issuer.public_key()).as_bytes();
            }),
            Some(NotAdmitted)
        );
        let mixed = EndpointPurposes::from_bits(
            EndpointPurposes::INNER_STREAM | EndpointPurposes::SEALED_CONTROL,
        )
        .map_err(|_| "purpose")?;
        assert_eq!(
            refused(&|request| request.purposes = mixed),
            Some(NotAdmitted)
        );

        let shared = EndpointIssue {
            signing_public_key: issuer.public_key(),
            ..fixture.endpoint()
        };
        assert_eq!(issuer.issue(&shared), Err(NotAdmitted));
        // The right length alone does not make a KEM key.
        let malformed = vec![0xff; RECIPIENT_PUBLIC_KEY_BYTES];
        for recipient_public_key in [&malformed[..], &fixture.recipient[1..]] {
            let request = EndpointIssue {
                recipient_public_key,
                ..fixture.endpoint()
            };
            assert_eq!(issuer.issue(&request), Err(Invalid));
        }
        Ok(())
    }

    #[test]
    fn requires_dedicated_issuer_version_current_enrollment_and_valid_signature() -> TestResult {
        let issuer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x11; 32])?;
        let credential = example()?;
        let node = NodeId::try_from_str("owner-node")?;
        let bytes = signed_record(&issuer, &credential)?;
        let scope = EndpointScope {
            deployment: "deployment",
            tenant: "tenant",
            plane: SealedControlPlane::Client,
        };
        let pin = EndpointIssuerPin::from_public_key(
            scope,
            "credential-issuer",
            NonZeroU32::MIN,
            issuer.public_key().as_ref().try_into()?,
        )?;
        let mut expected = EndpointEnrollment {
            scope,
            credential_digest: ContentDigest::of(&bytes),
            logical_id: "owner",
            node_id: &node,
            transport_fingerprint: [0x44; 32],
            role: &credential.role,
            recipient_version: NonZeroU32::MIN,
            signing_version: NonZeroU32::MIN,
            enrollment_revision: 10,
            policy_revision: 20,
            valid_until_ms: 150,
        };
        let verified = pin.verify(&bytes, &expected, EndpointUse::Direct, 100)?;
        assert_eq!(verified.credential(), &credential);
        assert!(
            pin.verify(&bytes, &expected, EndpointUse::Direct, 150)
                .is_err()
        );
        assert!(
            pin.verify(&bytes, &expected, EndpointUse::SealedControl, 100)
                .is_err()
        );

        let newer = EndpointIssuerPin::from_public_key(
            scope,
            "credential-issuer",
            NonZeroU32::new(2).ok_or("version")?,
            issuer.public_key().as_ref().try_into()?,
        )?;
        assert!(
            newer
                .verify(&bytes, &expected, EndpointUse::Direct, 100)
                .is_err()
        );

        expected.policy_revision += 1;
        assert!(
            pin.verify(&bytes, &expected, EndpointUse::Direct, 100)
                .is_err()
        );
        expected.policy_revision -= 1;

        let wrong_issuer = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[0x55; 32])?;
        let forged = signed_record(&wrong_issuer, &credential)?;
        expected.credential_digest = ContentDigest::of(&forged);
        assert_eq!(
            pin.verify(&forged, &expected, EndpointUse::Direct, 100)
                .err(),
            Some(EndpointCredentialError::Invalid),
        );
        Ok(())
    }
}
