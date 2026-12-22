//! Temporary endpoint enrollment for the two-node receipt test.

use std::{
    num::NonZeroU32,
    time::{SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::signature::{
    KeyPair, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use bytes::Bytes;
use harw_node_transport::{NodeIdentity, node_key_fingerprint};
use harw_protocol::e2ee::{
    SEALED_CONTROL_SIGNATURE_BYTES, SealedControlFrame, SealedControlPlane,
    child_info::{CHILD_INFO_MAX_LIFETIME_MS, SealedChildInfo},
    credential::{EndpointCredential, EndpointPurposes, EndpointRole, SignedEndpointCredential},
    receipt::{ChildInfoReceipt, SealedChildInfoOutcome, SignedChildInfoReceipt},
};
use harw_session_remote::endpoint_credentials::{
    ChildInfoAllocation, ChildInfoDestination, SealedMessageSigner, SealedRecipientKey,
    authenticate_child_info, seal_child_info,
};
use harw_types::{ContentDigest, SessionId};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{Grant, RecipientKeys, resolve_credentials};
use super::{Identity, Paths, TestResult};

const ISSUER: &str = "ac15-issuer";
const DEPLOYMENT: &str = "ac15-deployment";
const TENANT: &str = "ac15-tenant";
const INSTANCE: &str = "ac15-runtime";
const VERSION: NonZeroU32 = NonZeroU32::MIN;

pub(super) struct Materials {
    pub(super) grant: Grant,
    pub(super) keys: RecipientKeys,
    pub(super) frame: Bytes,
    pub(super) other_frame: Bytes,
    local_grant: Value,
    signing_seed: Zeroizing<[u8; 32]>,
    recipient_seed: Zeroizing<[u8; 32]>,
}

impl Materials {
    /// Remount the identical local grant and records. Neither the issuer nor
    /// the sending runtime's private material survives the issuance step.
    pub(super) fn target(&self) -> TestResult<(Grant, RecipientKeys)> {
        let grant: Grant = serde_json::from_value(self.local_grant.clone())?;
        let keys = RecipientKeys {
            issuer: self.keys.issuer,
            sender_credential: self.keys.sender_credential.clone(),
            recipient_credential: self.keys.recipient_credential.clone(),
            signer: SealedMessageSigner::from_seed(
                grant.recipient.signing_version,
                &self.signing_seed,
            )?,
            recipient: SealedRecipientKey::from_seed(
                grant.recipient.recipient_version,
                &self.recipient_seed,
            )?,
        };
        Ok((grant, keys))
    }
}

fn fresh() -> TestResult<Zeroizing<[u8; 32]>> {
    let mut bytes = Zeroizing::new([0; 32]);
    getrandom::fill(&mut bytes[..]).map_err(|_| "fixture randomness unavailable")?;
    Ok(bytes)
}

fn credential(
    issuer: &PqdsaKeyPair,
    ids: &Identity,
    node: &NodeIdentity,
    session: &SessionId,
    role: EndpointRole,
    signer: &SealedMessageSigner,
    encryption: &SealedRecipientKey,
) -> TestResult<Vec<u8>> {
    let record = EndpointCredential {
        issuer: ISSUER.into(),
        issuer_version: 1,
        deployment: DEPLOYMENT.into(),
        tenant: TENANT.into(),
        plane: SealedControlPlane::AgentInternal,
        logical_id: session.as_str().into(),
        node_id: node.node_id.as_str().into(),
        transport_fingerprint: node_key_fingerprint(&node.public_key).ok_or("transport key")?,
        serial: if matches!(&role, EndpointRole::Runtime { .. }) {
            1
        } else {
            2
        },
        role,
        recipient_version: 1,
        recipient_public_key: encryption.public_key().try_into()?,
        signing_version: 1,
        signing_public_key: signer.public_key().try_into()?,
        purposes: EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL)
            .map_err(|_| "credential purpose")?,
        not_before_ms: ids.now_ms,
        not_after_ms: ids.valid_until_ms.get(),
        enrollment_revision: 1,
        policy_revision: 1,
    };
    let transcript = record
        .issuer_signature_transcript()
        .map_err(|_| "issuer transcript")?;
    let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
    assert_eq!(issuer.sign(&transcript, &mut signature)?, signature.len());
    Ok(SignedEndpointCredential::encode(&record, &signature).map_err(|_| "endpoint credential")?)
}

pub(super) fn issue(
    paths: &Paths,
    ids: &Identity,
    sender: &NodeIdentity,
    recipient: &NodeIdentity,
) -> TestResult<Materials> {
    if sender.node_id == recipient.node_id || sender.public_key == recipient.public_key {
        return Err("independent test endpoints required".into());
    }
    let issuer = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
    let source_signing = fresh()?;
    let source_recipient = fresh()?;
    let source = SealedMessageSigner::from_seed(VERSION, &source_signing)?;
    let signing_seed = fresh()?;
    let recipient_seed = fresh()?;
    let signer = SealedMessageSigner::from_seed(VERSION, &signing_seed)?;
    let encryption = SealedRecipientKey::from_seed(VERSION, &recipient_seed)?;
    let keys = RecipientKeys {
        issuer: issuer.public_key().as_ref().try_into()?,
        sender_credential: credential(
            &issuer,
            ids,
            sender,
            &ids.child,
            EndpointRole::Runtime {
                instance: INSTANCE.into(),
                work_id: ids.work.as_str().into(),
                attempt: ids.attempt.get(),
                owner_epoch: ids.epoch.get(),
            },
            &source,
            &SealedRecipientKey::from_seed(VERSION, &source_recipient)?,
        )?,
        recipient_credential: credential(
            &issuer,
            ids,
            recipient,
            &ids.parent,
            EndpointRole::Owner {
                epoch: ids.epoch.get(),
            },
            &signer,
            &encryption,
        )?,
        signer,
        recipient: encryption,
    };
    // These local pins come from the enrolled nodes, never from a received frame.
    let context_id = ContentDigest::of(&fresh()?[..]);
    let local_grant = json!({
        "issuer": ISSUER, "issuer_version": 1,
        "deployment": DEPLOYMENT, "tenant": TENANT, "workspace": "ac15-workspace",
        "root": ids.root, "context_id": context_id,
        "grant_revision": ids.lease_epoch, "policy_revision": 1,
        "work_id": ids.work, "attempt": ids.attempt, "owner_epoch": ids.epoch,
        "valid_until_ms": ids.valid_until_ms,
        "journal": paths.target.join("journal"), "checkpoint_floor": paths.target.join("floor"),
        "sender": {
            "session": ids.child, "node": sender.node_id,
            "transport_key": ContentDigest::of(&sender.public_key),
            "credential": ContentDigest::of(&keys.sender_credential),
            "signing_version": 1, "recipient_version": 1, "revision": 1,
            "role": {
                "kind": "runtime", "instance": INSTANCE,
                "work_id": ids.work, "attempt": ids.attempt
            }
        },
        "recipient": {
            "session": ids.parent, "node": recipient.node_id,
            "transport_key": ContentDigest::of(&recipient.public_key),
            "credential": ContentDigest::of(&keys.recipient_credential),
            "signing_version": 1, "recipient_version": 1, "revision": 1,
            "role": { "kind": "owner" }
        }
    });
    let grant: Grant = serde_json::from_value(local_grant.clone())?;
    let (sender, recipient) = resolve_credentials(&grant, &keys, ids.now_ms)?;
    let context = grant.context();
    let destination = ChildInfoDestination {
        child: &ids.child,
        parent: &ids.parent,
        sender: &sender,
        recipient: &recipient,
        context: &context,
    };
    let seal = |index: u8, text: &str| -> TestResult<Bytes> {
        let allocation = ChildInfoAllocation {
            message_id: [0x51 + index; 16],
            sequence: u64::from(index),
            issued_at_ms: ids.now_ms,
            expires_at_ms: ids
                .valid_until_ms
                .get()
                .min(ids.now_ms.saturating_add(CHILD_INFO_MAX_LIFETIME_MS)),
        };
        let info = SealedChildInfo::new([0x71 + index; 16], text).map_err(|_| "child info")?;
        let sealed = seal_child_info(&destination, allocation, &source, &info, ids.now_ms)?;
        Ok(sealed.ciphertext().clone())
    };
    let frame = seal(0, "First observation")?;
    let other_frame = seal(1, "Second observation")?;
    Ok(Materials {
        grant,
        keys,
        frame,
        other_frame,
        local_grant,
        signing_seed,
        recipient_seed,
    })
}

/// A valid reply must be signed by the enrolled owner for the exact first
/// ciphertext. The original delivery window may have ended by the time of lookup.
pub(super) fn verify(materials: &Materials, receipt: &[u8]) -> TestResult {
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let grant = &materials.grant;
    let (sender, recipient) = resolve_credentials(grant, &materials.keys, now)?;
    let context = grant.context();
    let destination = ChildInfoDestination {
        child: &grant.sender.session,
        parent: &grant.recipient.session,
        sender: &sender,
        recipient: &recipient,
        context: &context,
    };
    let frame = SealedControlFrame::decode(&materials.frame).map_err(|_| "original frame")?;
    authenticate_child_info(&materials.frame, &destination, frame.header().issued_at_ms)?;
    let signed = SignedChildInfoReceipt::decode(receipt).map_err(|_| "signed receipt")?;
    let completed = signed.receipt.completed_at_ms;
    let expected = ChildInfoReceipt::from_frame(
        &materials.frame,
        SealedChildInfoOutcome::Consumed,
        completed,
    )
    .map_err(|_| "original receipt binding")?;
    if completed > now || signed.receipt != expected {
        return Err("receipt does not confirm the selected frame".into());
    }
    let transcript = expected
        .signature_transcript()
        .map_err(|_| "receipt transcript")?;
    UnparsedPublicKey::new(&ML_DSA_65, &recipient.credential().signing_public_key)
        .verify(&transcript, signed.signature)?;
    Ok(())
}
