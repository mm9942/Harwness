//! Operator numbers for a recipient ledger. Every path here only reads. The
//! readers used for recovery retire ciphertext and advance the floor, so
//! they are not used for a status.

use std::collections::BTreeSet;

use harw_protocol::e2ee::{MAX_SEALED_CONTROL_FRAME_BYTES, SealedControlFrame};
use harw_types::ContentDigest;
use serde::Serialize;

use super::{
    CHILD_INFO_STAGED, Error, SealedDeliveryLedger, child_info_reservation_is_live, child_info_slot,
};

/// Counts and times of one sealed queue, without content, keys or
/// identifiers. `None` means unknown or not applicable, never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SealedQueueStatus {
    pub queued_messages: u64,
    /// Unknown if the retained ciphertext of a queued message is unreadable.
    pub queued_bytes: Option<u64>,
    pub oldest_expires_at_ms: Option<u64>,
    pub delivery_lag_ms: Option<u64>,
    pub receipt_lag_ms: Option<u64>,
    /// Deliveries whose outcome is not proven yet.
    pub uncertain: u64,
    pub expired: u64,
    /// Not recorded by a recipient.
    pub retries: Option<u64>,
    /// A sender counts rejecting receipts since its first staged frame. A
    /// recipient counts the rejections its ledger still retains. Messages
    /// refused before their reservation, for example by an intake limit or
    /// for a bad signature, are not included.
    pub refusals: Option<u64>,
}

struct RetainedFrame {
    bytes: u64,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

impl SealedDeliveryLedger {
    /// Numbers for the operator from the retained reservations and evidence.
    pub fn queue_status(&self, now_ms: u64) -> Result<SealedQueueStatus, Error> {
        let _floor = self.floor.lock()?;
        let (state, head) = self.current_snapshot()?;
        // A wall clock behind the ledger must not make verification fail.
        let now_ms = now_ms.max(state.observed_at_ms);
        let recovery = self.recovery_floor(&state, u64::MAX)?;
        let references = self.child_info_references()?;
        let signed = head.signed_sequences(&self.floor)?;

        let rejected: BTreeSet<u64> = references
            .rejections
            .iter()
            .chain(&recovery.rejections)
            .map(|row| row.sequence)
            .collect();
        let associated: BTreeSet<u64> = references
            .proofs
            .iter()
            .map(|row| row.sequence)
            .chain(
                recovery
                    .consumed
                    .iter()
                    .chain(&recovery.correlations)
                    .map(|row| row.sequence),
            )
            .chain(rejected.iter().copied())
            .collect();

        let mut queued_messages = 0;
        let mut queued_bytes = Some(0_u64);
        let mut oldest_expires_at_ms: Option<u64> = None;
        let mut oldest_staged: Option<u64> = None;
        let mut oldest_unsigned: Option<u64> = None;
        let mut uncertain = 0;
        let mut expired = 0;

        for row in state
            .live
            .iter()
            .filter(|row| row.staged_child_info && !associated.contains(&row.sequence))
        {
            uncertain += 1;
            if now_ms >= row.expires_at_ms {
                expired += 1;
                continue;
            }
            let Some(frame) = self.retained_frame(CHILD_INFO_STAGED, row.frame)? else {
                queued_bytes = None;
                continue;
            };
            queued_messages += 1;
            queued_bytes = queued_bytes.map(|sum| sum.saturating_add(frame.bytes));
            oldest_expires_at_ms = earlier(oldest_expires_at_ms, frame.expires_at_ms);
            oldest_staged = earlier(oldest_staged, frame.issued_at_ms);
        }
        for proof in &references.proofs {
            let unsigned = !signed.contains(&proof.sequence);
            if unsigned && !child_info_reservation_is_live(&state, proof, now_ms) {
                expired += 1;
            }
            let Some(slot) = proof.slot else { continue };
            queued_messages += 1;
            let Some(frame) = self.retained_frame(&child_info_slot(slot), proof.frame)? else {
                queued_bytes = None;
                continue;
            };
            queued_bytes = queued_bytes.map(|sum| sum.saturating_add(frame.bytes));
            oldest_expires_at_ms = earlier(oldest_expires_at_ms, frame.expires_at_ms);
            if unsigned {
                oldest_unsigned = earlier(oldest_unsigned, frame.issued_at_ms);
            }
        }
        for rejection in references.rejections.iter().chain(&recovery.rejections) {
            if !signed.contains(&rejection.sequence) {
                oldest_unsigned = earlier(oldest_unsigned, rejection.observed_at_ms);
            }
        }

        Ok(SealedQueueStatus {
            queued_messages,
            queued_bytes,
            oldest_expires_at_ms,
            delivery_lag_ms: oldest_staged.map(|time| now_ms.saturating_sub(time)),
            receipt_lag_ms: oldest_unsigned.map(|time| now_ms.saturating_sub(time)),
            uncertain,
            expired,
            retries: None,
            refusals: u64::try_from(rejected.len()).ok(),
        })
    }

    /// Size and times of the exact retained frame. A missing or different
    /// file is unknown, not empty.
    fn retained_frame(
        &self,
        name: &str,
        expected: ContentDigest,
    ) -> Result<Option<RetainedFrame>, Error> {
        let Some(wire) = self
            .journal
            .files
            .read_optional(name, MAX_SEALED_CONTROL_FRAME_BYTES as u64)?
        else {
            return Ok(None);
        };
        if ContentDigest::of(&wire) != expected {
            return Ok(None);
        }
        let frame = SealedControlFrame::decode(&wire).map_err(|_| Error::Storage)?;
        Ok(Some(RetainedFrame {
            bytes: u64::try_from(wire.len()).map_err(|_| Error::Storage)?,
            issued_at_ms: frame.header().issued_at_ms,
            expires_at_ms: frame.header().expires_at_ms,
        }))
    }
}

fn earlier(prior: Option<u64>, time: u64) -> Option<u64> {
    Some(prior.map_or(time, |prior| prior.min(time)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use harw_protocol::e2ee::{
        SEALED_CONTROL_SIGNATURE_BYTES, SealedControlHeader, SealedControlPlane,
    };
    use harw_types::ItemId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn frame(scope: ContentDigest, sequence: u8) -> TestResult<(SealedControlHeader, Vec<u8>)> {
        let header = SealedControlHeader {
            plane: SealedControlPlane::AgentInternal,
            sender_credential: [1; 32],
            recipient_credential: [2; 32],
            context_commitment: *scope.as_bytes(),
            message_id: [3 + sequence; 16],
            issued_at_ms: 10 + u64::from(sequence),
            expires_at_ms: 100,
            sequence: u64::from(sequence),
            envelope_len: 1,
        };
        let wire = SealedControlFrame::encode(&header, b"c", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
            .map_err(|_| Error::Storage)?;
        Ok((header, wire))
    }

    fn contents(directories: [&Path; 2]) -> TestResult<Vec<(std::path::PathBuf, Vec<u8>)>> {
        let mut files = Vec::new();
        for directory in directories {
            for entry in std::fs::read_dir(directory)? {
                let path = entry?.path();
                files.push((path.clone(), std::fs::read(path)?));
            }
        }
        files.sort();
        Ok(files)
    }

    #[test]
    fn numbers_follow_reservation_correlation_and_rejection_without_writing() -> TestResult {
        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"recipient numbers");
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        let status = |now_ms: u64| -> TestResult<SealedQueueStatus> {
            let before = contents([&journal, &floor])?;
            let status = ledger.queue_status(now_ms)?;
            assert_eq!(contents([&journal, &floor])?, before);
            Ok(status)
        };
        let empty = SealedQueueStatus {
            queued_messages: 0,
            queued_bytes: Some(0),
            oldest_expires_at_ms: None,
            delivery_lag_ms: None,
            receipt_lag_ms: None,
            uncertain: 0,
            expired: 0,
            retries: None,
            refusals: Some(0),
        };
        assert_eq!(status(20)?, empty);

        let (header, first) = frame(scope, 0)?;
        let length = u64::try_from(first.len())?;
        ledger.reserve_child_info(&header, &first, 20)?;
        let staged = SealedQueueStatus {
            queued_messages: 1,
            queued_bytes: Some(length),
            oldest_expires_at_ms: Some(100),
            delivery_lag_ms: Some(20),
            uncertain: 1,
            ..empty
        };
        assert_eq!(status(30)?, staged);
        // A clock step back uses the retained time instead of failing.
        assert_eq!(status(1)?.delivery_lag_ms, Some(10));
        let late = status(100)?;
        assert_eq!((late.queued_messages, late.delivery_lag_ms), (0, None));
        assert_eq!((late.uncertain, late.expired), (1, 1));

        let result = ContentDigest::of(b"result");
        ledger.record_child_info_reference(&first, ItemId::new(), result, 31, 200)?;
        let correlated = SealedQueueStatus {
            delivery_lag_ms: None,
            receipt_lag_ms: Some(30),
            uncertain: 0,
            ..staged
        };
        assert_eq!(status(40)?, correlated);
        // The transcript row outlives its delivery window without a receipt.
        assert_eq!(status(150)?.expired, 1);

        let (header, second) = frame(scope, 1)?;
        ledger.reserve_child_info(&header, &second, 41)?;
        ledger.record_child_info_rejection(&second, 42, 200)?;
        let rejected = status(50)?;
        // The rejection is retained in both places but counts once.
        assert_eq!(rejected.refusals, Some(1));
        assert_eq!((rejected.uncertain, rejected.queued_messages), (0, 1));
        assert_eq!(rejected.receipt_lag_ms, Some(40));

        std::fs::remove_file(journal.join(child_info_slot(0)))?;
        let unknown = status(50)?;
        assert_eq!((unknown.queued_messages, unknown.queued_bytes), (1, None));
        assert_eq!(unknown.receipt_lag_ms, Some(8));
        Ok(())
    }
}
