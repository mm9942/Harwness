//! Retain the first signed receipt in the protected receiver directory.
//!
//! The reservation checkpoint also names the active receipt set. Write the
//! other slot first. A failed publication can leave an orphan, but no reader
//! can silently switch to that orphan or sign over a missing active set.

use std::collections::BTreeSet;

use harw_protocol::e2ee::receipt::{
    SEALED_CHILD_INFO_RECEIPT_BYTES, SealedChildInfoOutcome, SignedChildInfoReceipt,
};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::super::{
    ChildInfoDestination, SealedMessageSigner, child_info_receipt::verify_child_info_receipt,
    sign_committed_child_info_receipt, sign_rejected_child_info_receipt,
};
use super::{
    ChildInfoEvidence, Error, FLOOR, MAX_ACTIVE, MAX_FLOOR_BYTES, PrivateDirectory,
    SealedDeliveryCheckpoint, SealedDeliveryLedger, read_floor_record,
};

// Interrupted reservations can leave a separate, bounded set of protected
// rejections while every ordinary correlation is still within its grace time.
const MAX_RECEIPTS: usize = 2 * MAX_ACTIVE;
pub(super) const MAX_SET_BYTES: u64 = 2 * 1024 * 1024;

// Only a first successful publication upgrades an existing bare checkpoint.
// Older binaries reject the envelope because checkpoints deny unknown fields.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Floor {
    Bare(SealedDeliveryCheckpoint),
    WithReceipts(Anchored),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchored {
    checkpoint: SealedDeliveryCheckpoint,
    slot: Slot,
    digest: ContentDigest,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Slot {
    A,
    B,
}

impl Slot {
    fn file(self) -> &'static str {
        match self {
            Self::A => "child-info-receipts-a-v1.json",
            Self::B => "child-info-receipts-b-v1.json",
        }
    }
}

impl Floor {
    /// Validate the authoritative slot during an offline format upgrade.
    /// The issuer and operation still require verification on delivery.
    pub(super) fn check_upgrade<'a>(
        &self,
        record: impl FnOnce(&str) -> Option<&'a [u8]>,
    ) -> Result<(), Error> {
        if let Self::WithReceipts(head) = self {
            let bytes = record(head.slot.file()).ok_or(Error::Storage)?;
            if ContentDigest::of(bytes) != head.digest {
                return Err(Error::Conflict);
            }
            let receipts: Receipts = serde_json::from_slice(bytes).map_err(|_| Error::Storage)?;
            receipts.check(head.checkpoint, u64::MAX)?;
        }
        Ok(())
    }

    pub(super) fn checkpoint(&self) -> SealedDeliveryCheckpoint {
        match self {
            Self::Bare(checkpoint) => *checkpoint,
            Self::WithReceipts(head) => head.checkpoint,
        }
    }

    fn write(&self, files: &PrivateDirectory) -> Result<(), Error> {
        let bytes = serde_json::to_vec(self).map_err(|_| Error::Storage)?;
        files.write(FLOOR, &bytes, MAX_FLOOR_BYTES)
    }

    pub(super) fn validated_checkpoint(
        &self,
        files: &PrivateDirectory,
        admission_ms: Option<u64>,
    ) -> Result<SealedDeliveryCheckpoint, Error> {
        let receipts = self.load(files, admission_ms.unwrap_or(u64::MAX))?;
        if let Some(now) = admission_ms
            && receipts.entries.len() >= MAX_RECEIPTS
            && receipts.entries.iter().all(|row| row.retire_at_ms > now)
        {
            return Err(Error::Capacity);
        }
        Ok(self.checkpoint())
    }

    /// Sequences whose first signed receipt is still retained.
    pub(super) fn signed_sequences(
        &self,
        files: &PrivateDirectory,
    ) -> Result<BTreeSet<u64>, Error> {
        let receipts = self.load(files, u64::MAX)?;
        Ok(receipts.entries.iter().map(|row| row.sequence).collect())
    }

    fn load(&self, files: &PrivateDirectory, now_ms: u64) -> Result<Receipts, Error> {
        let Self::WithReceipts(head) = self else {
            return Ok(Receipts {
                scope: self.checkpoint().scope,
                observed_at_ms: 0,
                entries: Vec::new(),
            });
        };
        let bytes = files.read(head.slot.file(), MAX_SET_BYTES)?;
        if ContentDigest::of(&bytes) != head.digest {
            return Err(Error::Conflict);
        }
        let receipts: Receipts = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
        receipts.check(self.checkpoint(), now_ms)?;
        Ok(receipts)
    }

    fn publish(&self, files: &PrivateDirectory, receipts: &Receipts) -> Result<(), Error> {
        let slot = match self {
            Self::WithReceipts(head) if matches!(head.slot, Slot::A) => Slot::B,
            _ => Slot::A,
        };
        let bytes = serde_json::to_vec(receipts).map_err(|_| Error::Storage)?;
        files.write(slot.file(), &bytes, MAX_SET_BYTES)?;
        Self::WithReceipts(Anchored {
            checkpoint: self.checkpoint(),
            slot,
            digest: ContentDigest::of(&bytes),
        })
        .write(files)
    }
}

/// Preserve any existing receipt commitment across reservation and recovery.
/// The caller holds the same independent lock throughout both writes.
pub(super) fn advance(
    files: &PrivateDirectory,
    prior: SealedDeliveryCheckpoint,
    next: SealedDeliveryCheckpoint,
) -> Result<(), Error> {
    let mut floor = read_floor_record(files, prior.scope)?;
    if floor.checkpoint() != prior || !next.covers(prior) {
        return Err(Error::Conflict);
    }
    match &mut floor {
        Floor::Bare(checkpoint) => *checkpoint = next,
        Floor::WithReceipts(head) => head.checkpoint = next,
    }
    floor.write(files)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipts {
    scope: ContentDigest,
    observed_at_ms: u64,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    sequence: u64,
    retire_at_ms: u64,
    evidence: ContentDigest,
    signed_hex: String,
}

impl Receipts {
    fn check(&self, checkpoint: SealedDeliveryCheckpoint, now_ms: u64) -> Result<(), Error> {
        if now_ms < self.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        let mut sequences = BTreeSet::new();
        if self.scope != checkpoint.scope
            || self.entries.is_empty()
            || self.entries.len() > MAX_RECEIPTS
            || self.entries.iter().any(|entry| {
                entry.sequence >= checkpoint.next_sequence
                    || !sequences.insert(entry.sequence)
                    || entry.retire_at_ms <= self.observed_at_ms
                    || entry.signed_hex.len() != 2 * SEALED_CHILD_INFO_RECEIPT_BYTES
                    || !entry
                        .signed_hex
                        .as_bytes()
                        .iter()
                        .all(u8::is_ascii_hexdigit)
            })
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct EvidenceId {
    sequence: u64,
    retire_at_ms: u64,
    digest: ContentDigest,
}

impl ChildInfoEvidence {
    fn identity(&self) -> Result<EvidenceId, Error> {
        let (sequence, retire_at_ms, bytes) = match self {
            Self::Transcript(proof) => {
                // A retired recovery slot does not change the archived item.
                let mut reference = proof.clone();
                reference.slot = None;
                (
                    proof.sequence,
                    proof.retire_at_ms,
                    serde_json::to_vec(&("consumed-v1", reference)),
                )
            }
            Self::Rejected(rejection) => (
                rejection.sequence,
                rejection.retire_at_ms,
                serde_json::to_vec(&("rejected-v1", rejection)),
            ),
        };
        Ok(EvidenceId {
            sequence,
            retire_at_ms,
            digest: ContentDigest::of(&bytes.map_err(|_| Error::Storage)?),
        })
    }

    fn verify(
        &self,
        signed: &[u8],
        wire: &[u8],
        destination: &ChildInfoDestination<'_>,
        now_ms: u64,
    ) -> Result<(), Error> {
        let outcome = verify_child_info_receipt(signed, wire, destination, now_ms)
            .map_err(|_| Error::NotAdmitted)?;
        let receipt = SignedChildInfoReceipt::decode(signed)
            .map_err(|_| Error::Storage)?
            .receipt;
        match (self, outcome) {
            (Self::Transcript(reference), SealedChildInfoOutcome::Consumed)
                if reference.matches_receipt(&receipt) =>
            {
                Ok(())
            }
            (Self::Rejected(rejection), SealedChildInfoOutcome::RejectedAfterReservation)
                if rejection.matches_receipt(&receipt, now_ms) =>
            {
                Ok(())
            }
            _ => Err(Error::Conflict),
        }
    }
}

impl SealedDeliveryLedger {
    /// Return the first published signature for this exact live reservation.
    /// The caller must fence the current attempt and independently confirm
    /// any transcript evidence against the committed recipient archive on
    /// every lookup. A retained receipt alone confers no authority.
    pub fn retained_child_info_receipt(
        &self,
        wire: &[u8],
        confirmed: &ChildInfoEvidence,
        destination: &ChildInfoDestination<'_>,
        signer: &SealedMessageSigner,
        now_ms: u64,
    ) -> Result<Vec<u8>, Error> {
        let _floor = self.floor.lock()?;
        let (state, floor) = self.current_snapshot()?;
        if now_ms < state.observed_at_ms
            || now_ms >= destination.sender.valid_until_ms()
            || now_ms >= destination.recipient.valid_until_ms()
            || !signer.matches_credential(destination.recipient)
        {
            return Err(Error::NotAdmitted);
        }
        let current = self
            .child_info_evidence_locked(wire, now_ms, &state)?
            .ok_or(Error::NotAdmitted)?;
        let id = current.identity()?;
        if id != confirmed.identity()? {
            return Err(Error::Conflict);
        }
        let mut receipts = floor.load(&self.floor, now_ms)?;
        if let Some(saved) = receipts
            .entries
            .iter()
            .find(|row| row.sequence == id.sequence)
        {
            if saved.evidence != id.digest || saved.retire_at_ms != id.retire_at_ms {
                return Err(Error::Conflict);
            }
            let signed = hex::decode(&saved.signed_hex).map_err(|_| Error::Storage)?;
            current.verify(&signed, wire, destination, now_ms)?;
            return Ok(signed);
        }
        receipts.entries.retain(|entry| now_ms < entry.retire_at_ms);
        if receipts.entries.len() >= MAX_RECEIPTS {
            return Err(Error::Capacity);
        }
        let signed = match &current {
            ChildInfoEvidence::Transcript(proof) => {
                sign_committed_child_info_receipt(wire, proof, destination, signer, now_ms)
            }
            ChildInfoEvidence::Rejected(rejection) => {
                sign_rejected_child_info_receipt(wire, rejection, destination, signer, now_ms)
            }
        }
        .map_err(|_| Error::NotAdmitted)?;
        current.verify(&signed, wire, destination, now_ms)?;
        receipts.observed_at_ms = now_ms;
        receipts.entries.push(Entry {
            sequence: id.sequence,
            retire_at_ms: id.retire_at_ms,
            evidence: id.digest,
            signed_hex: hex::encode(&signed),
        });
        receipts.check(floor.checkpoint(), now_ms)?;
        floor.publish(&self.floor, &receipts)?;
        Ok(signed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_rejections_fit_beside_a_full_correlation_window() -> Result<(), Error> {
        let checkpoint = SealedDeliveryCheckpoint {
            scope: ContentDigest::of(b"private receipt context"),
            next_sequence: u64::MAX,
            state: ContentDigest::of(b"current reservation"),
        };
        let mut receipts = Receipts {
            scope: checkpoint.scope,
            observed_at_ms: 2,
            entries: (1..=MAX_RECEIPTS)
                .map(|index| Entry {
                    sequence: u64::MAX - u64::try_from(index).unwrap_or_default(),
                    retire_at_ms: u64::MAX,
                    evidence: ContentDigest::of(&index.to_le_bytes()),
                    signed_hex: "ff".repeat(SEALED_CHILD_INFO_RECEIPT_BYTES),
                })
                .collect(),
        };
        receipts.check(checkpoint, 3)?;
        let bytes = serde_json::to_vec(&receipts).map_err(|_| Error::Storage)?;
        assert!(u64::try_from(bytes.len()).is_ok_and(|length| length <= MAX_SET_BYTES));
        let anchored = Floor::WithReceipts(Anchored {
            checkpoint,
            slot: Slot::B,
            digest: ContentDigest::of(&bytes),
        });
        let floor = serde_json::to_vec(&anchored).map_err(|_| Error::Storage)?;
        assert!(u64::try_from(floor.len()).is_ok_and(|length| length <= MAX_FLOOR_BYTES));
        assert!(serde_json::from_slice::<SealedDeliveryCheckpoint>(&floor).is_err());
        assert_eq!(receipts.check(checkpoint, 1), Err(Error::NotAdmitted));
        receipts.entries[0].sequence = receipts.entries[1].sequence;
        assert_eq!(receipts.check(checkpoint, 3), Err(Error::Conflict));
        Ok(())
    }
}
