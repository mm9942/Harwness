//! Composition for an independently enrolled and durably admitted ChildInfo recipient.

use std::{
    future::Future,
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
};

use harw_node_listener::internal_probe::{
    ChildInfoAttemptRegistration, InternalPeerAdmission, InternalProbeIntake,
    InternalSealedChildInfoHandler, SealedChildInfoIntakeOutcome, SealedChildInfoReceiptOutcome,
};
use harw_node_transport::node_key_fingerprint;
use harw_protocol::e2ee::{
    SealedControlFrame, SealedControlPlane,
    child_info::{SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION, SealedChildInfo},
    context::{ControlFence, SealedControlContext},
    credential::{EndpointRole, MESSAGE_PUBLIC_KEY_BYTES},
};
use harw_session_remote::endpoint_credentials::{
    ChildInfoDestination, ChildInfoEvidence, ChildInfoTranscriptReference, EndpointEnrollment,
    EndpointIssuerPin, EndpointScope, EndpointUse, SealedDeliveryLedger, SealedMessageSigner,
    SealedRecipientKey, VerifiedEndpointCredential,
};
use harw_types::{ContentDigest, NodeId, SessionId};

#[path = "child_info_recipient/channels.rs"]
mod channels;
pub(super) use channels::Channels;
#[path = "child_info_recipient/direct.rs"]
mod direct;
pub(super) use direct::{DirectKeys, register as register_direct};

#[cfg(test)]
#[path = "child_info_recipient/authorized_read.rs"]
mod authorized_read;
#[cfg(feature = "onion-child-info-broker")]
#[path = "child_info_recipient/broker.rs"]
pub(super) mod broker;
#[path = "child_info_recipient/deadline.rs"]
mod deadline;
#[path = "child_info_recipient/ingress.rs"]
mod ingress;
#[allow(dead_code, reason = "no reviewed transport carries sealed objects yet")]
#[path = "child_info_recipient/object.rs"]
mod object;
use deadline::GrantDeadline;
use ingress::{
    SealedChildInfoDeliveryError, SealedChildInfoIngress, SealedChildInfoIntake,
    receive_sealed_child_info,
};

const RECEIPT_GRACE_MS: u64 = 10 * 60 * 1000;

/// An owner-bound adapter for the exact root, child, parent and work fence.
/// Implementations hold the durable attempt and owner epoch through
/// `with_live_attempt` and check the active controller lease during enqueue.
pub(super) trait ChildInfoOwner: Send + Sync + 'static {
    fn channels(&self) -> Option<&Channels> {
        None
    }

    /// Fast revocation snapshot used on the listener's async accept path.
    fn is_current(&self, grant: &Grant) -> bool;

    fn with_live_attempt<T>(&self, grant: &Grant, effect: impl FnOnce() -> T) -> Option<T>;

    fn identify(&self, grant: &Grant, info: &SealedChildInfo<'_>) -> Option<ContentDigest>;

    fn enqueue(&self, grant: &Grant, info: &SealedChildInfo<'_>, expected: ContentDigest) -> bool;

    /// Query the durable recipient transcript for this exact row and digest.
    fn has_committed<'a>(
        &'a self,
        grant: &'a Grant,
        evidence: &'a ChildInfoTranscriptReference,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>>;
}

/// All endpoint material and storage are supplied by the already-admitted
/// owner's configuration. Credential bytes never select their own pins.
pub(super) struct RecipientKeys {
    pub(super) issuer: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    pub(super) sender_credential: Vec<u8>,
    pub(super) recipient_credential: Vec<u8>,
    pub(super) recipient: SealedRecipientKey,
    pub(super) signer: SealedMessageSigner,
}

struct Recipient<O, Keys = RecipientKeys, Ledger = SealedDeliveryLedger> {
    grant: Grant,
    keys: Keys,
    owner: O,
    ledger: Ledger,
    deadline: GrantDeadline,
    io: Mutex<()>,
}

/// Bind an already provisioned ledger and exact work attempt. Callers keep
/// the registration for the lifetime of the durable owner grant.
pub(super) fn register<O: ChildInfoOwner>(
    intake: &InternalProbeIntake,
    grant: Grant,
    sender_transport_key: Vec<u8>,
    keys: RecipientKeys,
    owner: O,
    receipt_only: Option<ContentDigest>,
) -> Result<ChildInfoAttemptRegistration, String> {
    let access = DirectAccess::new(receipt_only)?;
    if owner.channels().is_some()
        || grant.journal.as_os_str().is_empty()
        || grant.checkpoint_floor.as_os_str().is_empty()
    {
        return Err("sealed receipt custody is unavailable".into());
    }
    validate_grant(intake, &grant, &sender_transport_key)?;
    let context = grant
        .context()
        .commitment()
        .map_err(|_| "invalid child information context")?;
    let ledger = SealedDeliveryLedger::reopen(&grant.journal, &grant.checkpoint_floor, context)
        .map_err(|error| error.to_string())?;
    let receiver = Arc::new(Recipient {
        deadline: GrantDeadline::observe(grant.valid_until_ms.get()),
        grant,
        keys,
        ledger,
        owner,
        io: Mutex::new(()),
    });
    let time = receiver.time().ok_or("child information grant expired")?;
    let _ = receiver.resolve_credentials(time)?;
    let owner = Arc::downgrade(&receiver);
    intake
        .register_child_info_attempt(
            receiver.grant.sender.node.clone(),
            sender_transport_key,
            context,
            Arc::new(Handler { receiver, access }),
            move || {
                owner.upgrade().is_some_and(|receiver| {
                    receiver.time().is_some() && receiver.owner.is_current(&receiver.grant)
                })
            },
        )
        .map_err(|error| error.to_string())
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
        EndpointUse::SealedControl,
    )
}

pub(super) fn credentials_for<'a>(
    grant: &Grant,
    public_key: &[u8; MESSAGE_PUBLIC_KEY_BYTES],
    sender_wire: &'a [u8],
    recipient_wire: &'a [u8],
    time: u64,
    purpose: EndpointUse,
) -> Result<
    (
        VerifiedEndpointCredential<'a>,
        VerifiedEndpointCredential<'a>,
    ),
    String,
> {
    let issuer = EndpointIssuerPin::from_public_key(
        grant.scope(),
        &grant.issuer,
        grant.issuer_version,
        public_key,
    )
    .map_err(|error| error.to_string())?;
    let sender = grant
        .sender
        .verify_for(grant, &issuer, sender_wire, time, purpose)?;
    let recipient = grant
        .recipient
        .verify_for(grant, &issuer, recipient_wire, time, purpose)?;
    Ok((sender, recipient))
}

fn validate_grant(
    intake: &InternalProbeIntake,
    grant: &Grant,
    sender_transport_key: &[u8],
) -> Result<(), String> {
    if !grant.matches_work()
        || !matches!(&grant.sender.role, Role::Runtime { .. })
        || grant.sender.session == grant.recipient.session
        || node_key_fingerprint(sender_transport_key)
            != Some(*grant.sender.transport_key.as_bytes())
        || intake.local_node_id() != &grant.recipient.node
        || intake.local_key_fingerprint() != *grant.recipient.transport_key.as_bytes()
    {
        return Err("child information grant does not match enrolled endpoints".into());
    }
    Ok(())
}

impl<O: ChildInfoOwner, Keys, Ledger> Recipient<O, Keys, Ledger> {
    fn time(&self) -> Option<u64> {
        self.deadline
            .effective_time()
            .filter(|now| *now < self.grant.valid_until_ms.get() && self.deadline.is_live())
    }

    fn resolves_peer(&self, peer: &InternalPeerAdmission) -> bool {
        peer.transport_is_live()
            && peer.node_id() == &self.grant.sender.node
            && peer.key_fingerprint() == *self.grant.sender.transport_key.as_bytes()
            && peer.local_node_id() == &self.grant.recipient.node
            && peer.local_key_fingerprint() == *self.grant.recipient.transport_key.as_bytes()
    }
}

impl<O: ChildInfoOwner> Recipient<O> {
    fn resolve_credentials(
        &self,
        time: u64,
    ) -> Result<
        (
            VerifiedEndpointCredential<'_>,
            VerifiedEndpointCredential<'_>,
        ),
        String,
    > {
        resolve_credentials(&self.grant, &self.keys, time)
    }

    fn accept_fenced(
        &self,
        peer: &InternalPeerAdmission,
        wire: &[u8],
    ) -> SealedChildInfoIntakeOutcome {
        use SealedChildInfoIntakeOutcome::{Rejected, Uncertain};
        let Ok(_io) = self.io.lock() else {
            return Uncertain;
        };
        self.owner
            .with_live_attempt(&self.grant, || {
                self.deliver(wire, SealedChildInfoIntake::New, || {
                    self.resolves_peer(peer)
                })
            })
            .unwrap_or(Rejected)
    }

    /// The caller holds the owner's durable attempt fence and recipient I/O lock.
    fn deliver(
        &self,
        wire: &[u8],
        mode: SealedChildInfoIntake,
        admitted: impl Fn() -> bool,
    ) -> SealedChildInfoIntakeOutcome {
        use SealedChildInfoIntakeOutcome::{Accepted, Rejected, Uncertain};
        let Ok(frame) = SealedControlFrame::decode(wire) else {
            return Rejected;
        };
        let Some(time) = self.time().filter(|_| admitted()) else {
            return Rejected;
        };
        let Ok((sender, recipient)) = self.resolve_credentials(time) else {
            return Rejected;
        };
        let context = self.grant.context();
        let destination = ChildInfoDestination {
            child: &self.grant.sender.session,
            parent: &self.grant.recipient.session,
            sender: &sender,
            recipient: &recipient,
            context: &context,
        };
        let retain_until = self
            .grant
            .valid_until_ms
            .get()
            .min(sender.credential().not_after_ms)
            .min(recipient.credential().not_after_ms)
            .min(
                frame
                    .header()
                    .expires_at_ms
                    .saturating_add(RECEIPT_GRACE_MS),
            );
        let expires_at = frame.header().expires_at_ms.min(retain_until);
        let current = || admitted() && self.time().is_some_and(|now| now < expires_at);
        let result = receive_sealed_child_info(
            SealedChildInfoIngress {
                bytes: wire,
                admitted: &destination,
                key: &self.keys.recipient,
                deliveries: &self.ledger,
                now_ms: time,
            },
            retain_until,
            mode,
            &current,
            |_, _, info| self.owner.identify(&self.grant, info),
            |_, _, info, expected| self.owner.enqueue(&self.grant, info, expected),
        );
        match result {
            Ok(()) if current() => Accepted,
            Ok(()) | Err(SealedChildInfoDeliveryError::Uncertain) => Uncertain,
            Err(
                SealedChildInfoDeliveryError::Invalid | SealedChildInfoDeliveryError::NotAdmitted,
            ) => Rejected,
        }
    }

    fn ledger_evidence(
        &self,
        wire: &[u8],
        admitted: impl Fn() -> bool,
    ) -> Result<ChildInfoEvidence, SealedChildInfoReceiptOutcome> {
        use SealedChildInfoReceiptOutcome::{Pending, Rejected, Unavailable};
        let Some(time) = self.time().filter(|_| admitted()) else {
            return Err(Rejected);
        };
        self.ledger
            .child_info_evidence(wire, time)
            .map_err(|_| Unavailable)?
            .ok_or(Pending)
    }

    fn sign_fenced(
        &self,
        wire: &[u8],
        proven: &ChildInfoEvidence,
        admitted: impl Fn() -> bool,
        retire_ciphertext: bool,
    ) -> SealedChildInfoReceiptOutcome {
        use SealedChildInfoReceiptOutcome::{Found, Rejected, Unavailable};
        let Ok(_io) = self.io.lock() else {
            return Unavailable;
        };
        self.owner
            .with_live_attempt(&self.grant, || {
                let Some(time) = self.time().filter(|_| admitted()) else {
                    return Rejected;
                };
                let evidence = match self.ledger_evidence(wire, &admitted) {
                    Ok(evidence) if matches_receipt_evidence(proven, &evidence) => evidence,
                    Ok(_) => return Unavailable,
                    Err(outcome) => return outcome,
                };
                let Ok((sender, recipient)) = self.resolve_credentials(time) else {
                    return Rejected;
                };
                let context = self.grant.context();
                let destination = ChildInfoDestination {
                    child: &self.grant.sender.session,
                    parent: &self.grant.recipient.session,
                    sender: &sender,
                    recipient: &recipient,
                    context: &context,
                };
                let Ok(receipt) = self.ledger.retained_child_info_receipt(
                    wire,
                    proven,
                    &destination,
                    &self.keys.signer,
                    time,
                ) else {
                    return Unavailable;
                };
                if retire_ciphertext && let ChildInfoEvidence::Transcript(reference) = &evidence {
                    let Some(now) = self.time().filter(|_| admitted()) else {
                        return Unavailable;
                    };
                    if self
                        .ledger
                        .retire_child_info_ciphertext(reference, now)
                        .is_err()
                    {
                        return Unavailable;
                    }
                }
                // Publication and retirement can cross the evidence or enrollment deadline.
                if self
                    .ledger_evidence(wire, &admitted)
                    .is_ok_and(|current| matches_receipt_evidence(proven, &current))
                    && self.time().is_some_and(|now| {
                        now < sender.valid_until_ms() && now < recipient.valid_until_ms()
                    })
                    && admitted()
                {
                    Found(receipt.into())
                } else {
                    Unavailable
                }
            })
            .unwrap_or(Unavailable)
    }
}

pub(super) struct DirectAccess(Option<ContentDigest>);

impl DirectAccess {
    pub(super) fn new(receipt_only: Option<ContentDigest>) -> Result<Self, String> {
        if receipt_only.is_some_and(|pin| pin.as_bytes() == &[0; 32]) {
            return Err("invalid ChildInfo receipt commitment".into());
        }
        Ok(Self(receipt_only))
    }

    fn accepts_delivery(&self) -> bool {
        self.0.is_none()
    }

    fn allows_receipt(&self, wire: &[u8]) -> bool {
        self.0.is_none_or(|pin| pin == ContentDigest::of(wire))
    }
}

struct Handler<O> {
    receiver: Arc<Recipient<O>>,
    access: DirectAccess,
}

impl<O: ChildInfoOwner> InternalSealedChildInfoHandler for Handler<O> {
    fn tenant_scope(&self) -> Option<ContentDigest> {
        Some(self.receiver.grant.tenant_scope())
    }

    fn accept<'a>(
        &'a self,
        peer: &'a InternalPeerAdmission,
        wire: bytes::Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoIntakeOutcome> + Send + 'a>> {
        if !self.access.accepts_delivery() {
            return Box::pin(std::future::ready(SealedChildInfoIntakeOutcome::Rejected));
        }
        let receiver = self.receiver.clone();
        let peer = peer.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || receiver.accept_fenced(&peer, &wire))
                .await
                .unwrap_or(SealedChildInfoIntakeOutcome::Uncertain)
        })
    }

    fn receipt<'a>(
        &'a self,
        peer: &'a InternalPeerAdmission,
        wire: bytes::Bytes,
    ) -> Pin<Box<dyn Future<Output = SealedChildInfoReceiptOutcome> + Send + 'a>> {
        use SealedChildInfoReceiptOutcome::{Pending, Rejected, Unavailable};
        if !self.access.allows_receipt(&wire) {
            return Box::pin(std::future::ready(Rejected));
        }
        let receiver = self.receiver.clone();
        let peer = peer.clone();
        Box::pin(async move {
            let lookup = {
                let wire = wire.clone();
                let peer = peer.clone();
                let receiver = receiver.clone();
                tokio::task::spawn_blocking(move || {
                    let _io = receiver.io.lock().map_err(|_| Unavailable)?;
                    receiver
                        .owner
                        .with_live_attempt(&receiver.grant, || {
                            receiver.ledger_evidence(&wire, || receiver.resolves_peer(&peer))
                        })
                        .unwrap_or(Err(Rejected))
                })
                .await
            };
            let evidence = match lookup {
                Ok(Ok(evidence)) => evidence,
                Ok(Err(outcome)) => return outcome,
                Err(_) => return Unavailable,
            };
            if let ChildInfoEvidence::Transcript(reference) = &evidence {
                match receiver
                    .owner
                    .has_committed(&receiver.grant, reference)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Pending,
                    Err(()) => return Unavailable,
                }
            }
            tokio::task::spawn_blocking(move || {
                receiver.sign_fenced(&wire, &evidence, || receiver.resolves_peer(&peer), false)
            })
            .await
            .unwrap_or(Unavailable)
        })
    }
}

fn matches_receipt_evidence(proven: &ChildInfoEvidence, current: &ChildInfoEvidence) -> bool {
    match (proven, current) {
        (ChildInfoEvidence::Transcript(proven), ChildInfoEvidence::Transcript(current)) => {
            // The ledger proved identical frame/sequence/message selectors by
            // looking up the same wire twice. Retirement can remove its slot
            // without changing the exact archived result already checked.
            proven.item == current.item && proven.result_digest == current.result_digest
        }
        (ChildInfoEvidence::Rejected(proven), ChildInfoEvidence::Rejected(current)) => {
            proven == current
        }
        _ => false,
    }
}

#[cfg(test)]
#[test]
fn receipt_only_never_accepts_delivery_and_checks_the_entire_wire() -> Result<(), String> {
    let wire = b"sealed frame";
    let access = DirectAccess::new(Some(ContentDigest::of(wire)))?;
    assert!(!access.accepts_delivery());
    assert!(access.allows_receipt(wire));
    assert!(!access.allows_receipt(b"sealed framE"));
    assert!(!access.allows_receipt(b"sealed frame\0"));
    let normal = DirectAccess::new(None)?;
    assert!(normal.accepts_delivery());
    assert!(normal.allows_receipt(wire));
    assert!(normal.allows_receipt(b"other frame"));
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub(super) issuer: String,
    pub(super) issuer_version: NonZeroU32,
    pub(super) deployment: String,
    pub(super) tenant: String,
    pub(super) workspace: String,
    pub(super) root: SessionId,
    pub(super) context_id: ContentDigest,
    pub(super) grant_revision: NonZeroU64,
    pub(super) policy_revision: NonZeroU64,
    pub(super) work_id: String,
    pub(super) attempt: NonZeroU32,
    pub(super) owner_epoch: NonZeroU64,
    pub(super) valid_until_ms: NonZeroU64,
    #[serde(default)]
    pub(super) journal: PathBuf,
    #[serde(default)]
    pub(super) checkpoint_floor: PathBuf,
    pub(super) sender: Enrollment,
    pub(super) recipient: Enrollment,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    pub(super) session: SessionId,
    pub(super) node: NodeId,
    pub(super) transport_key: ContentDigest,
    pub(super) credential: ContentDigest,
    pub(super) signing_version: NonZeroU32,
    pub(super) recipient_version: NonZeroU32,
    pub(super) revision: NonZeroU64,
    pub(super) role: Role,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Role {
    Owner,
    Runtime {
        instance: String,
        work_id: String,
        attempt: NonZeroU32,
    },
}

impl Enrollment {
    fn verify_for<'wire>(
        &self,
        grant: &Grant,
        issuer: &EndpointIssuerPin<'_>,
        wire: &'wire [u8],
        time: u64,
        purpose: EndpointUse,
    ) -> Result<VerifiedEndpointCredential<'wire>, String> {
        let epoch = grant.owner_epoch.get();
        let role = match &self.role {
            Role::Owner => EndpointRole::Owner { epoch },
            Role::Runtime {
                instance,
                work_id,
                attempt,
            } => EndpointRole::Runtime {
                instance: instance.clone(),
                work_id: work_id.clone(),
                attempt: attempt.get(),
                owner_epoch: epoch,
            },
        };
        let enrollment = EndpointEnrollment {
            scope: grant.scope(),
            credential_digest: self.credential,
            logical_id: self.session.as_str(),
            node_id: &self.node,
            transport_fingerprint: *self.transport_key.as_bytes(),
            role: &role,
            recipient_version: self.recipient_version,
            signing_version: self.signing_version,
            enrollment_revision: self.revision.get(),
            policy_revision: grant.policy_revision.get(),
            valid_until_ms: grant.valid_until_ms.get(),
        };
        issuer
            .verify(wire, &enrollment, purpose, time)
            .map_err(|error| error.to_string())
    }
}

impl Grant {
    pub(super) fn matches_work(&self) -> bool {
        let work = match &self.recipient.role {
            Role::Owner => &self.sender.role,
            role @ Role::Runtime { .. } => role,
        };
        matches!(work, Role::Runtime { work_id, attempt, .. }
            if work_id == &self.work_id && *attempt == self.attempt)
    }

    fn scope(&self) -> EndpointScope<'_> {
        EndpointScope {
            deployment: &self.deployment,
            tenant: &self.tenant,
            plane: SealedControlPlane::AgentInternal,
        }
    }

    /// Names the tenant for the shared intake budget without exposing it.
    pub(super) fn tenant_scope(&self) -> ContentDigest {
        let mut scope = b"harw:sealed-intake:tenant:v1\0".to_vec();
        for part in [&self.deployment, &self.tenant] {
            scope.extend_from_slice(&(part.len() as u64).to_be_bytes());
            scope.extend_from_slice(part.as_bytes());
        }
        ContentDigest::of(&scope)
    }

    pub(super) fn context(&self) -> SealedControlContext<'_> {
        SealedControlContext {
            context_id: *self.context_id.as_bytes(),
            plane: SealedControlPlane::AgentInternal,
            deployment: &self.deployment,
            tenant: &self.tenant,
            workspace: &self.workspace,
            channel: SEALED_CHILD_INFO_CHANNEL,
            operation: SEALED_CHILD_INFO_OPERATION,
            sender_credential: self.sender.credential,
            recipient_credential: self.recipient.credential,
            sender_signing_version: self.sender.signing_version,
            recipient_kem_version: self.recipient.recipient_version,
            grant_revision: self.grant_revision,
            policy_revision: self.policy_revision,
            fence: ControlFence::Work {
                work_id: &self.work_id,
                attempt: self.attempt,
                owner_epoch: self.owner_epoch,
            },
        }
    }
}
