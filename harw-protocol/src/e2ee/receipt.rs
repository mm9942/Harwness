//! Bounded signed terminal receipts for sealed child information.

use harw_types::ContentDigest;

use super::{SEALED_CONTROL_SIGNATURE_BYTES, SealedControlFrame, SealedControlPlane};

const MAGIC: [u8; 4] = *b"HWR1";
const DOMAIN: &[u8] = b"harw:sealed-child-info:terminal-receipt:blake3-256:v1\0";
const BODY_BYTES: usize = 133;
pub const SEALED_CHILD_INFO_RECEIPT_BYTES: usize = BODY_BYTES + SEALED_CONTROL_SIGNATURE_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedChildInfoOutcome {
    Consumed,
    RejectedAfterReservation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ChildInfoReceipt {
    pub outcome: SealedChildInfoOutcome,
    pub context: [u8; 32],
    pub ciphertext: [u8; 32],
    pub recipient: [u8; 32],
    pub message_id: [u8; 16],
    pub sequence: u64,
    pub completed_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidReceipt;

impl ChildInfoReceipt {
    pub fn from_frame(
        wire: &[u8],
        outcome: SealedChildInfoOutcome,
        completed_at_ms: u64,
    ) -> Result<Self, InvalidReceipt> {
        let frame = SealedControlFrame::decode(wire).map_err(|_| InvalidReceipt)?;
        let header = frame.header();
        if header.plane != SealedControlPlane::AgentInternal
            || completed_at_ms < header.issued_at_ms
        {
            return Err(InvalidReceipt);
        }
        Ok(Self {
            outcome,
            context: header.context_commitment,
            ciphertext: *ContentDigest::of(wire).as_bytes(),
            recipient: header.recipient_credential,
            message_id: header.message_id,
            sequence: header.sequence,
            completed_at_ms,
        })
    }

    fn body(self) -> Result<[u8; BODY_BYTES], InvalidReceipt> {
        if self.context == [0; 32]
            || self.ciphertext == [0; 32]
            || self.recipient == [0; 32]
            || self.message_id == [0; 16]
            || self.completed_at_ms == 0
        {
            return Err(InvalidReceipt);
        }
        let mut bytes = [0; BODY_BYTES];
        bytes[..4].copy_from_slice(&MAGIC);
        bytes[4] = match self.outcome {
            SealedChildInfoOutcome::Consumed => 1,
            SealedChildInfoOutcome::RejectedAfterReservation => 2,
        };
        bytes[5..37].copy_from_slice(&self.context);
        bytes[37..69].copy_from_slice(&self.ciphertext);
        bytes[69..101].copy_from_slice(&self.recipient);
        bytes[101..117].copy_from_slice(&self.message_id);
        bytes[117..125].copy_from_slice(&self.sequence.to_be_bytes());
        bytes[125..133].copy_from_slice(&self.completed_at_ms.to_be_bytes());
        Ok(bytes)
    }

    pub fn signature_transcript(self) -> Result<Vec<u8>, InvalidReceipt> {
        let mut transcript = Vec::from(DOMAIN);
        transcript.extend_from_slice(ContentDigest::of(&self.body()?).as_bytes());
        Ok(transcript)
    }
}

pub struct SignedChildInfoReceipt<'a> {
    pub receipt: ChildInfoReceipt,
    pub signature: &'a [u8; SEALED_CONTROL_SIGNATURE_BYTES],
}

impl SignedChildInfoReceipt<'_> {
    pub fn encode(
        receipt: ChildInfoReceipt,
        signature: &[u8; SEALED_CONTROL_SIGNATURE_BYTES],
    ) -> Result<Vec<u8>, InvalidReceipt> {
        let mut wire = Vec::with_capacity(SEALED_CHILD_INFO_RECEIPT_BYTES);
        wire.extend_from_slice(&receipt.body()?);
        wire.extend_from_slice(signature);
        Ok(wire)
    }
}

impl<'a> SignedChildInfoReceipt<'a> {
    pub fn decode(wire: &'a [u8]) -> Result<Self, InvalidReceipt> {
        if wire.len() != SEALED_CHILD_INFO_RECEIPT_BYTES || wire[..4] != MAGIC {
            return Err(InvalidReceipt);
        }
        let outcome = match wire[4] {
            1 => SealedChildInfoOutcome::Consumed,
            2 => SealedChildInfoOutcome::RejectedAfterReservation,
            _ => return Err(InvalidReceipt),
        };
        let receipt = ChildInfoReceipt {
            outcome,
            context: wire[5..37].try_into().map_err(|_| InvalidReceipt)?,
            ciphertext: wire[37..69].try_into().map_err(|_| InvalidReceipt)?,
            recipient: wire[69..101].try_into().map_err(|_| InvalidReceipt)?,
            message_id: wire[101..117].try_into().map_err(|_| InvalidReceipt)?,
            sequence: u64::from_be_bytes(wire[117..125].try_into().map_err(|_| InvalidReceipt)?),
            completed_at_ms: u64::from_be_bytes(
                wire[125..133].try_into().map_err(|_| InvalidReceipt)?,
            ),
        };
        receipt.body()?;
        let signature = wire[BODY_BYTES..].try_into().map_err(|_| InvalidReceipt)?;
        Ok(Self { receipt, signature })
    }
}
