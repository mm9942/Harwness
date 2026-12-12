//! Sign and verify endpoint evidence for the exact sealed child information.

use aws_lc_rs::signature::UnparsedPublicKey;
use harw_protocol::e2ee::{
    SealedControlFrame,
    receipt::{ChildInfoReceipt, SealedChildInfoOutcome, SignedChildInfoReceipt},
};

use super::{
    AuthenticatedSealedControl, ChildInfoDestination, ChildInfoRejection,
    ChildInfoTranscriptReference, EndpointCredentialError, EndpointUse, ML_DSA_65,
    SealedMessageSigner,
};

/// Sign an outcome already persisted by the recipient domain owner.
/// The caller must obtain that evidence before invoking this function.
pub fn sign_child_info_receipt(
    authenticated: &AuthenticatedSealedControl<'_>,
    destination: &ChildInfoDestination<'_>,
    signer: &SealedMessageSigner,
    outcome: SealedChildInfoOutcome,
    completed_at_ms: u64,
) -> Result<Vec<u8>, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let receipt = ChildInfoReceipt::from_frame(authenticated.wire(), outcome, completed_at_ms)
        .map_err(|_| Invalid)?;
    if !signer.matches_credential(destination.recipient)
        || !current_recipient(destination, &receipt, completed_at_ms)
        || !matches_frame(authenticated.frame(), destination)
    {
        return Err(NotAdmitted);
    }
    let signature = signer.sign(&receipt.signature_transcript().map_err(|_| Invalid)?)?;
    SignedChildInfoReceipt::encode(receipt, &signature).map_err(|_| Invalid)
}

/// Issue a consumption receipt after the recipient archive confirmed the
/// exact journal reference. The reference binds previously authenticated
/// ciphertext even when its original delivery window has closed.
pub fn sign_committed_child_info_receipt(
    wire: &[u8],
    reference: &ChildInfoTranscriptReference,
    destination: &ChildInfoDestination<'_>,
    signer: &SealedMessageSigner,
    observed_at_ms: u64,
) -> Result<Vec<u8>, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let frame = SealedControlFrame::decode(wire).map_err(|_| Invalid)?;
    let receipt =
        ChildInfoReceipt::from_frame(wire, SealedChildInfoOutcome::Consumed, observed_at_ms)
            .map_err(|_| Invalid)?;
    if !reference.matches_receipt(&receipt)
        || !signer.matches_credential(destination.recipient)
        || !current_recipient(destination, &receipt, observed_at_ms)
        || !matches_frame(&frame, destination)
    {
        return Err(NotAdmitted);
    }
    let signature = signer.sign(&receipt.signature_transcript().map_err(|_| Invalid)?)?;
    SignedChildInfoReceipt::encode(receipt, &signature).map_err(|_| Invalid)
}

/// Issue a rejection receipt from the journal's exact no-admission proof.
pub fn sign_rejected_child_info_receipt(
    wire: &[u8],
    rejection: &ChildInfoRejection,
    destination: &ChildInfoDestination<'_>,
    signer: &SealedMessageSigner,
    observed_at_ms: u64,
) -> Result<Vec<u8>, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let frame = SealedControlFrame::decode(wire).map_err(|_| Invalid)?;
    let receipt = ChildInfoReceipt::from_frame(
        wire,
        SealedChildInfoOutcome::RejectedAfterReservation,
        rejection.observed_at_ms,
    )
    .map_err(|_| Invalid)?;
    if !rejection.matches_receipt(&receipt, observed_at_ms)
        || !signer.matches_credential(destination.recipient)
        || !current_recipient(destination, &receipt, observed_at_ms)
        || !matches_frame(&frame, destination)
    {
        return Err(NotAdmitted);
    }
    let signature = signer.sign(&receipt.signature_transcript().map_err(|_| Invalid)?)?;
    SignedChildInfoReceipt::encode(receipt, &signature).map_err(|_| Invalid)
}

/// Verify a stored receipt with the independently enrolled recipient's
/// dedicated signing key. Verification can outlast the frame's delivery
/// deadline while the recipient enrollment remains current.
pub(super) fn verify_child_info_receipt(
    wire: &[u8],
    pending: &[u8],
    destination: &ChildInfoDestination<'_>,
    now_ms: u64,
) -> Result<SealedChildInfoOutcome, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let signed = SignedChildInfoReceipt::decode(wire).map_err(|_| Invalid)?;
    let receipt = signed.receipt;
    let pending_frame = SealedControlFrame::decode(pending).map_err(|_| Invalid)?;
    let expected = ChildInfoReceipt::from_frame(pending, receipt.outcome, receipt.completed_at_ms)
        .map_err(|_| Invalid)?;
    if receipt != expected
        || !current_recipient(destination, &receipt, now_ms)
        || !matches_frame(&pending_frame, destination)
    {
        return Err(NotAdmitted);
    }
    let transcript = receipt.signature_transcript().map_err(|_| Invalid)?;
    UnparsedPublicKey::new(
        &ML_DSA_65,
        &destination.recipient.credential().signing_public_key,
    )
    .verify(&transcript, signed.signature)
    .map_err(|_| Invalid)?;
    Ok(receipt.outcome)
}

fn current_recipient(
    destination: &ChildInfoDestination<'_>,
    receipt: &ChildInfoReceipt,
    now_ms: u64,
) -> bool {
    let recipient = destination.recipient;
    recipient.purpose == EndpointUse::SealedControl
        && &receipt.recipient == recipient.digest.as_bytes()
        && recipient.credential().not_before_ms <= receipt.completed_at_ms
        && receipt.completed_at_ms <= now_ms
        && now_ms < recipient.valid_until_ms
}

fn matches_frame(frame: &SealedControlFrame<'_>, destination: &ChildInfoDestination<'_>) -> bool {
    let header = frame.header();
    header.plane == destination.context.plane
        && destination.admits(header.issued_at_ms, header.expires_at_ms)
        && &header.sender_credential == destination.sender.digest.as_bytes()
        && &header.recipient_credential == destination.recipient.digest.as_bytes()
        && destination
            .context
            .commitment()
            .is_ok_and(|scope| scope.as_bytes() == &header.context_commitment)
}
