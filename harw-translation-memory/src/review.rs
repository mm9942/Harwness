//! A reviewed group is one settled translation piece, not a batch of provider calls.
//! The native owner authenticates the installation, approval, job, result digest and
//! manifest. These inputs are never deserialized from app, model or tool messages.
//! Use the owner's existing transaction, receipt journal and live revocation check.

use super::{Custody, Decision, Error, Grant, Head, Hint, Memory, Result, Review};
use harw_app_adapter::private_job::{Charge, Digest, JobRef, PieceReceipt, PieceRef, StageRequest};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

/// Stable host slot ID, absolute UTF-8 offsets and hash of unmodified source bytes.
/// Two equal strings in different runs must have different IDs and ranges.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSlot {
    pub id: u64,
    pub span: (u32, u32),
    pub source_hash: Digest,
}

impl SourceSlot {
    /// Map a fresh, already authorized Browser or Reader capture onto a single
    /// continuous source piece. The owner independently checks PageProjection
    /// (including originals, dialect and Reader coordinates) before calling.
    /// Use the frozen source ID and ordered slot IDs from that approval.
    ///
    /// Offsets are absolute in the original run. No normalization, separators,
    /// substring search or reordering. A gap requires a different approved piece.
    pub fn from_snapshot(
        piece: PieceRef,
        approved: harw_app_adapter::SourceRef,
        slot_ids: &[u64],
        snapshot: &harw_app_adapter::Snapshot,
        original_run: &str,
    ) -> Result<Vec<Self>> {
        if approved.document == 0 || approved.revision == 0
            || snapshot.source != approved || piece.source_revision != approved.revision
            || piece.edition_or_work == 0 || piece.chunker_version == 0
            || piece.protected_group_digest == [0; 32]
        {
            return Err(Error::Stale);
        }
        let (start, end) = piece.utf8_range;
        if start >= end || slot_ids.is_empty() || slot_ids.len() != snapshot.slots.len() {
            return Err(Error::Invalid);
        }
        // Match the PageProjection source ceilings before hashing or allocating.
        if slot_ids.len() > 64 || end - start > 32_768 {
            return Err(Error::Limit);
        }
        checked_range(original_run, piece.utf8_range, piece.source_hash)?;
        let mut cursor = start;
        let mut slots = Vec::with_capacity(slot_ids.len());
        for (index, (&id, captured)) in slot_ids.iter().zip(&snapshot.slots).enumerate() {
            if id == 0 || slot_ids[..index].contains(&id) {
                return Err(Error::Invalid);
            }
            if id != captured.id {
                return Err(Error::Stale);
            }
            let text = captured.text.as_str();
            if text.len() > 4096 {
                return Err(Error::Limit);
            }
            if text.trim().is_empty()
                || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                return Err(Error::Invalid);
            }
            let length = u32::try_from(text.len()).map_err(|_| Error::Limit)?;
            let next = cursor.checked_add(length).ok_or(Error::Invalid)?;
            if next > end || original_run.get(cursor as usize..next as usize) != Some(text) {
                return Err(Error::Stale);
            }
            slots.push(Self {
                id,
                span: (cursor, next),
                source_hash: Sha256::digest(text.as_bytes()).into(),
            });
            cursor = next;
        }
        if cursor != end {
            return Err(Error::Stale);
        }
        Ok(slots)
    }
}

/// Frozen at approval. The host resolves the opaque protected-group digest
/// against its immutable manifest, never from an echoed list of aliases.
pub struct Approval<'a> {
    pub job: JobRef,
    pub request: &'a StageRequest,
    pub projection: Digest,
    pub grant_epoch: u64,
    pub slots: &'a [SourceSlot],
}

/// Obtained independently from the live owner and settled delivery journal.
pub struct Settlement<'a> {
    pub receipt: &'a PieceReceipt,
    pub claim_epoch: u64,
    pub grant_epoch: u64,
    pub result_digest: Digest,
    pub live_slots: &'a [SourceSlot],
    pub original_run: &'a str,
}

/// Each assertion needs its own reviewed subject and sense. One assertion
/// cannot borrow another slot's quote, even when the text happens to match.
pub struct Confirmed<'a> {
    pub grant: &'a Grant<'a>,
    /// Frozen by the approving owner for this exact subject and sense.
    pub approved_commitment: Digest,
    /// Independently recomputed by the authenticated worker (Stage::review_commitment).
    pub live_commitment: Digest,
    pub slot_id: u64,
    pub review: Review,
    pub decision: Decision,
}

/// Sealed with the assertion. The owner journal remains authoritative for
/// recovery and billing. No translated passage or complete source is retained.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Provenance {
    slot: SourceSlot,
    owner_commitment: Digest,
    manifest: Digest,
    job: u64,
    operation: u64,
    attempt: u64,
    claim_epoch: u64,
    grant_epoch: u64,
    input: Digest,
    dependencies: Digest,
    execution: Digest,
    projection: Digest,
    result: Digest,
}

fn checked_range(run: &str, (start, end): (u32, u32), hash: Digest) -> Result<()> {
    if start >= end || run.len() > 2_097_152 {
        return Err(Error::Invalid);
    }
    let text = run.get(start as usize..end as usize).ok_or(Error::Invalid)?;
    if Digest::from(Sha256::digest(text.as_bytes())) != hash {
        return Err(Error::Stale);
    }
    Ok(())
}

impl Hint {
    /// Recheck the exact source occurrence before local projection. For a
    /// series link use the source edition's run, never the destination run.
    pub fn verify_source(&self, current: PieceRef, original_run: &str) -> Result<()> {
        if current != self.evidence || self.span.0 < current.utf8_range.0
            || self.span.1 > current.utf8_range.1
        {
            return Err(Error::Stale);
        }
        checked_range(original_run, current.utf8_range, current.source_hash)?;
        checked_range(original_run, self.span, self.quote_hash)
    }
}

impl Approval<'_> {
    fn verify(&self, live: &Settlement<'_>) -> Result<()> {
        let request = self.request;
        let receipt = live.receipt;
        if self.grant_epoch == 0 || self.grant_epoch != live.grant_epoch
            || self.job != request.job_ref || request.claim_epoch != live.claim_epoch
            || receipt.charge_state != Charge::Reported
            || receipt.result_digest != live.result_digest
        {
            return Err(Error::Denied);
        }
        receipt.check_commit(request, self.projection).map_err(|_| Error::Stale)?;
        if self.slots.is_empty() || self.slots.len() > 256 || self.slots != live.live_slots {
            return Err(Error::Invalid);
        }
        let piece = request.piece_ref;
        checked_range(live.original_run, piece.utf8_range, piece.source_hash)?;
        let mut cursor = piece.utf8_range.0;
        let mut seen = BTreeSet::new();
        for slot in self.slots {
            if slot.id == 0 || !seen.insert(slot.id) || slot.span.0 != cursor
                || slot.span.1 > piece.utf8_range.1
            {
                return Err(Error::Invalid);
            }
            checked_range(live.original_run, slot.span, slot.source_hash)?;
            cursor = slot.span.1;
        }
        if cursor != piece.utf8_range.1 { return Err(Error::Invalid); }
        Ok(())
    }
}

impl<S: Custody> Memory<'_, S> {
    /// Commit up to eight approved facts with a single encrypted head change.
    /// For SQLite attach the custody to the same transaction as the owner head
    /// and receipt. Publish and recheck authorization before the owner commits.
    /// A lost response requires original journal reconciliation, never a resend.
    pub fn confirm_reviewed(
        &mut self,
        expected: Head,
        now: u64,
        approval: &Approval<'_>,
        live: &Settlement<'_>,
        entries: Vec<Confirmed<'_>>,
    ) -> Result<Head> {
        if entries.is_empty() || entries.len() > 8 { return Err(Error::Limit); }
        approval.verify(live)?;
        let graph_revision = entries[0].grant.graph_revision;
        let mut rows = Vec::with_capacity(entries.len());
        let mut subjects = BTreeSet::new();
        let mut commitments = BTreeSet::new();
        let receipt = live.receipt;
        for entry in entries {
            let grant = entry.grant;
            let d = entry.decision;
            if entry.approved_commitment == [0; 32]
                || entry.approved_commitment != entry.live_commitment
                || !commitments.insert(entry.approved_commitment)
                || grant.graph_revision != graph_revision || grant.job != approval.job
                || grant.target != approval.request.piece_ref
                || d.piece != grant.target || !subjects.insert((d.subject, d.sense))
            {
                return Err(Error::Denied);
            }
            grant.plan.check_stage(
                approval.request, grant.job, live.claim_epoch, now, grant.evidence,
            ).map_err(|_| Error::Denied)?;
            let slot = approval.slots.iter().find(|s| s.id == entry.slot_id)
                .ok_or(Error::Invalid)?;
            if d.span.0 < slot.span.0 || d.span.1 > slot.span.1 {
                return Err(Error::Invalid);
            }
            let proof = Provenance {
                slot: *slot,
                owner_commitment: entry.approved_commitment,
                manifest: approval.job.manifest,
                job: approval.job.job,
                operation: receipt.operation_id,
                attempt: receipt.attempt_id,
                claim_epoch: receipt.claim_epoch,
                grant_epoch: approval.grant_epoch,
                input: approval.request.input_digest,
                dependencies: receipt.dependency_digest,
                execution: receipt.execution_digest,
                projection: receipt.projection_digest,
                result: receipt.result_digest,
            };
            let row = self.prepare(
                grant, expected, now, &entry.review, d, live.original_run, Some(proof),
            )?;
            rows.push((row, entry.review));
        }
        let mut book = self.read(expected)?;
        let mut changed = false;
        for (row, review) in rows {
            changed |= book.append(row, review)?;
        }
        if changed { self.write(expected, book) } else { Ok(expected) }
    }
}
