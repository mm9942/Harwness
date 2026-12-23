//! One-use visit secret of a Files connection, sealed by a client device for
//! its host. The host reserves each context in memory and uses it up with the
//! first attempt to open it. The durable agent ledger is not involved: a
//! context never outlives its connection.

use core::num::{NonZeroU32, NonZeroU64};

use harw_protocol::e2ee::{
    SealedControlHeader, SealedControlPlane,
    context::{ControlFence, SealedControlContext},
};
use harw_types::ContentDigest;
use zeroize::Zeroizing;

use super::{
    EndpointCredential, EndpointCredentialError, EndpointRole, SealedMessageSigner,
    SealedRecipientKey, VerifiedEndpointCredential, authenticate_sealed_control,
    prepare_sealed_control,
};

const CHANNEL: &str = "cloud-files";
const WORKSPACE: &str = "cloud-files";
const OPERATION: &str = "cloud-files.visit/v1";
const MAX_LIFETIME_MS: u64 = 5 * 60 * 1000;

/// Both ends of one visit and the context that the host minted for it.
pub struct ClientVisitDestination<'a> {
    pub client: &'a VerifiedEndpointCredential<'a>,
    pub host: &'a VerifiedEndpointCredential<'a>,
    pub context_id: [u8; 32],
}

impl ClientVisitDestination<'_> {
    fn context(&self) -> Result<SealedControlContext<'_>, EndpointCredentialError> {
        let client = self.client.credential();
        let host = self.host.credential();
        let is_device = |end: &EndpointCredential| {
            end.role == EndpointRole::Device
                && end.plane == SealedControlPlane::Client
                && end.logical_id == end.node_id
        };
        if !is_device(client)
            || !is_device(host)
            || host.deployment != host.node_id
            || client.node_id == host.node_id
        {
            return Err(EndpointCredentialError::NotAdmitted);
        }
        Ok(SealedControlContext {
            context_id: self.context_id,
            plane: SealedControlPlane::Client,
            deployment: &host.deployment,
            tenant: &host.tenant,
            workspace: WORKSPACE,
            channel: CHANNEL,
            operation: OPERATION,
            sender_credential: self.client.digest,
            recipient_credential: self.host.digest,
            sender_signing_version: key_version(client.signing_version)?,
            recipient_kem_version: key_version(host.recipient_version)?,
            grant_revision: NonZeroU64::MIN,
            policy_revision: NonZeroU64::MIN,
            fence: ControlFence::Unfenced,
        })
    }

    /// Binds the context, the tenant and both credentials.
    pub fn commitment(&self) -> Result<ContentDigest, EndpointCredentialError> {
        self.context()?
            .commitment()
            .map_err(|_| EndpointCredentialError::NotAdmitted)
    }
}

fn key_version(version: u64) -> Result<NonZeroU32, EndpointCredentialError> {
    u32::try_from(version)
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or(EndpointCredentialError::NotAdmitted)
}

/// Seal the visit secret once. `now_ms` is the time that the host stated with
/// the context.
pub fn seal_client_visit(
    destination: &ClientVisitDestination<'_>,
    signer: &SealedMessageSigner,
    secret: &[u8; 32],
    now_ms: u64,
) -> Result<Vec<u8>, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let ClientVisitDestination { client, host, .. } = destination;
    let context = destination.context()?;
    if !signer.matches_credential(client) || *secret == [0; 32] {
        return Err(NotAdmitted);
    }
    let mut message_id = [0; 16];
    getrandom::fill(&mut message_id).map_err(|_| Invalid)?;
    if message_id == [0; 16] {
        return Err(Invalid);
    }
    let header = SealedControlHeader {
        plane: context.plane,
        sender_credential: *context.sender_credential.as_bytes(),
        recipient_credential: *context.recipient_credential.as_bytes(),
        context_commitment: *context.commitment().map_err(|_| NotAdmitted)?.as_bytes(),
        message_id,
        issued_at_ms: now_ms,
        expires_at_ms: now_ms
            .checked_add(MAX_LIFETIME_MS)
            .ok_or(Invalid)?
            .min(client.credential().not_after_ms)
            .min(host.credential().not_after_ms),
        sequence: 0,
        envelope_len: 0,
    };
    let frame = prepare_sealed_control(header, client, host, &context, now_ms, secret)?;
    let signature = signer.sign(&frame.signature_transcript()?)?;
    frame.finish(&signature)
}

/// A context that the host minted for one connection. It cannot be copied, so
/// that opening uses it up.
pub struct ClientVisitReservation {
    context_id: [u8; 32],
}

impl ClientVisitReservation {
    pub fn mint() -> Result<Self, EndpointCredentialError> {
        let mut context_id = [0; 32];
        getrandom::fill(&mut context_id).map_err(|_| EndpointCredentialError::Invalid)?;
        if context_id == [0; 32] {
            return Err(EndpointCredentialError::Invalid);
        }
        Ok(Self { context_id })
    }

    #[must_use]
    pub fn context_id(&self) -> [u8; 32] {
        self.context_id
    }
}

/// Open the one envelope of a reserved context. The reservation is consumed
/// even when opening fails, so no context can be tried twice. Returns the
/// secret and the commitment that both ends derive their keys from.
pub fn open_client_visit(
    reservation: ClientVisitReservation,
    wire: &[u8],
    client: &VerifiedEndpointCredential<'_>,
    host: &VerifiedEndpointCredential<'_>,
    key: &SealedRecipientKey,
    now_ms: u64,
    current_grant: impl Fn() -> bool,
) -> Result<(Zeroizing<[u8; 32]>, ContentDigest), EndpointCredentialError> {
    use EndpointCredentialError::NotAdmitted;
    let destination = ClientVisitDestination {
        client,
        host,
        context_id: reservation.context_id,
    };
    let commitment = destination.commitment()?;
    let control = authenticate_sealed_control(wire, client, host, &destination.context()?, now_ms)
        .map_err(|_| NotAdmitted)?;
    let header = control.frame().header();
    if header.expires_at_ms.saturating_sub(header.issued_at_ms) > MAX_LIFETIME_MS
        || header.sequence != 0
    {
        return Err(NotAdmitted);
    }
    // The consumed reservation is the replay check: this context exists only
    // here and is gone after this call.
    let plaintext = control
        .open_exact(key, now_ms, current_grant, |_| Ok(()))
        .map_err(|_| NotAdmitted)?;
    let mut secret = Zeroizing::new([0_u8; 32]);
    if plaintext.as_bytes().len() != secret.len() {
        return Err(NotAdmitted);
    }
    secret.copy_from_slice(plaintext.as_bytes());
    if *secret == [0; 32] {
        return Err(NotAdmitted);
    }
    Ok((secret, commitment))
}

#[cfg(test)]
mod tests {
    use harw_protocol::e2ee::credential::{EndpointPurposes, MESSAGE_PUBLIC_KEY_BYTES};
    use harw_types::NodeId;

    use super::super::{
        EndpointEnrollment, EndpointIssue, EndpointIssuer, EndpointIssuerPin, EndpointScope,
        EndpointUse,
    };
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const NOW: u64 = 1_790_000_000_000;
    const UNTIL: u64 = NOW + 60 * 60 * 1000;

    /// One end with a self-issued credential.
    struct End {
        node: NodeId,
        fingerprint: [u8; 32],
        role: EndpointRole,
        plane: SealedControlPlane,
        issuer_key: [u8; MESSAGE_PUBLIC_KEY_BYTES],
        signer: SealedMessageSigner,
        receiver: SealedRecipientKey,
        wire: Vec<u8>,
    }

    fn scope(plane: SealedControlPlane) -> EndpointScope<'static> {
        EndpointScope {
            deployment: "host",
            tenant: "tenant",
            plane,
        }
    }

    impl End {
        fn new(
            node: &str,
            seed: u8,
            role: EndpointRole,
            plane: SealedControlPlane,
        ) -> TestResult<Self> {
            let node = NodeId::try_from_str(node)?;
            let fingerprint = [seed; 32];
            let signer = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[seed + 1; 32])?;
            let receiver = SealedRecipientKey::from_seed(NonZeroU32::MIN, &[seed + 2; 32])?;
            let issuer = EndpointIssuer::from_seed(
                scope(plane),
                "issuer",
                NonZeroU32::MIN,
                &[seed + 3; 32],
            )?;
            let wire = issuer.issue(&EndpointIssue {
                logical_id: node.as_str(),
                node_id: &node,
                transport_fingerprint: fingerprint,
                role: role.clone(),
                recipient_version: NonZeroU32::MIN,
                recipient_public_key: receiver.public_key(),
                signing_version: NonZeroU32::MIN,
                signing_public_key: signer.public_key(),
                purposes: EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL)
                    .map_err(|_| "purposes")?,
                not_before_ms: NOW - 1000,
                not_after_ms: UNTIL,
                enrollment_revision: NonZeroU64::MIN,
                policy_revision: NonZeroU64::MIN,
                serial: NonZeroU64::MIN,
            })?;
            Ok(Self {
                node,
                fingerprint,
                role,
                plane,
                issuer_key: *issuer.public_key(),
                signer,
                receiver,
                wire,
            })
        }

        fn device(node: &str, seed: u8) -> TestResult<Self> {
            Self::new(node, seed, EndpointRole::Device, SealedControlPlane::Client)
        }

        fn verified(&self) -> TestResult<VerifiedEndpointCredential<'_>> {
            let scope = scope(self.plane);
            let pin = EndpointIssuerPin::from_public_key(
                scope,
                "issuer",
                NonZeroU32::MIN,
                &self.issuer_key,
            )?;
            Ok(pin.verify(
                &self.wire,
                &EndpointEnrollment {
                    scope,
                    credential_digest: ContentDigest::of(&self.wire),
                    logical_id: self.node.as_str(),
                    node_id: &self.node,
                    transport_fingerprint: self.fingerprint,
                    role: &self.role,
                    recipient_version: NonZeroU32::MIN,
                    signing_version: NonZeroU32::MIN,
                    enrollment_revision: 1,
                    policy_revision: 1,
                    valid_until_ms: UNTIL,
                },
                EndpointUse::SealedControl,
                NOW,
            )?)
        }
    }

    fn reserved() -> ClientVisitReservation {
        ClientVisitReservation {
            context_id: [7; 32],
        }
    }

    #[test]
    fn secret_opens_only_in_its_own_context() -> TestResult {
        let client = End::device("phone", 0x10)?;
        let host = End::device("host", 0x20)?;
        let (sender, recipient) = (client.verified()?, host.verified()?);
        let destination = ClientVisitDestination {
            client: &sender,
            host: &recipient,
            context_id: [7; 32],
        };
        assert!(seal_client_visit(&destination, &host.signer, &[9; 32], NOW).is_err());
        assert!(seal_client_visit(&destination, &client.signer, &[0; 32], NOW).is_err());
        let wire = seal_client_visit(&destination, &client.signer, &[9; 32], NOW)?;
        let open = |reservation, key: &SealedRecipientKey, now_ms, granted: bool| {
            open_client_visit(
                reservation,
                &wire,
                &sender,
                &recipient,
                key,
                now_ms,
                || granted,
            )
        };
        let (secret, commitment) = open(reserved(), &host.receiver, NOW + 1, true)?;
        assert_eq!(*secret, [9; 32]);
        assert_eq!(commitment, destination.commitment()?);
        let other = ClientVisitReservation::mint()?;
        assert_ne!(other.context_id(), [7; 32]);
        for refused in [
            open(other, &host.receiver, NOW, true),
            open(reserved(), &client.receiver, NOW, true),
            open(reserved(), &host.receiver, NOW, false),
            open(reserved(), &host.receiver, NOW + MAX_LIFETIME_MS, true),
        ] {
            assert_eq!(refused.err(), Some(EndpointCredentialError::NotAdmitted));
        }
        Ok(())
    }

    #[test]
    fn other_roles_and_planes_are_refused() -> TestResult {
        let runtime = EndpointRole::Runtime {
            instance: "runtime".into(),
            work_id: "work".into(),
            attempt: 1,
            owner_epoch: 1,
        };
        let client = SealedControlPlane::Client;
        let internal = SealedControlPlane::AgentInternal;
        for (role, plane) in [
            (EndpointRole::Owner { epoch: 1 }, client),
            (runtime, client),
            (EndpointRole::Device, internal),
        ] {
            let odd_client = End::new("phone", 0x10, role.clone(), plane)?;
            let odd_host = End::new("host", 0x20, role, plane)?;
            for (client, host) in [
                (&odd_client, &End::device("host", 0x20)?),
                (&End::device("phone", 0x10)?, &odd_host),
                (&odd_client, &odd_host),
            ] {
                let (sender, recipient) = (client.verified()?, host.verified()?);
                let destination = ClientVisitDestination {
                    client: &sender,
                    host: &recipient,
                    context_id: [7; 32],
                };
                assert_eq!(
                    seal_client_visit(&destination, &client.signer, &[9; 32], NOW).err(),
                    Some(EndpointCredentialError::NotAdmitted)
                );
                assert!(destination.commitment().is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn long_lifetime_and_later_sequence_are_refused() -> TestResult {
        let client = End::device("phone", 0x10)?;
        let host = End::device("host", 0x20)?;
        let (sender, recipient) = (client.verified()?, host.verified()?);
        let destination = ClientVisitDestination {
            client: &sender,
            host: &recipient,
            context_id: [7; 32],
        };
        let context = destination.context()?;
        for (lifetime_ms, sequence, admitted) in [
            (MAX_LIFETIME_MS, 0, true),
            (MAX_LIFETIME_MS + 1, 0, false),
            (MAX_LIFETIME_MS, 1, false),
        ] {
            let header = SealedControlHeader {
                plane: context.plane,
                sender_credential: *context.sender_credential.as_bytes(),
                recipient_credential: *context.recipient_credential.as_bytes(),
                context_commitment: *destination.commitment()?.as_bytes(),
                message_id: [3; 16],
                issued_at_ms: NOW,
                expires_at_ms: NOW + lifetime_ms,
                sequence,
                envelope_len: 0,
            };
            let frame =
                prepare_sealed_control(header, &sender, &recipient, &context, NOW, &[9; 32])?;
            let signature = client.signer.sign(&frame.signature_transcript()?)?;
            let wire = frame.finish(&signature)?;
            let opened = open_client_visit(
                reserved(),
                &wire,
                &sender,
                &recipient,
                &host.receiver,
                NOW,
                || true,
            );
            assert_eq!(opened.is_ok(), admitted);
        }
        Ok(())
    }
}
