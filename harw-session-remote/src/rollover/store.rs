//! Descriptor-anchored route state and a write-ahead uncertainty marker.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    unlink_at, write_atomic_at_with_outcome,
};
use harw_protocol::onion_rollover::hub_observer::{HubObserverCheckpoint, HubObserverScope};
use serde::{Deserialize, Serialize};

use super::archive::DecisionArchive;
use super::*;

const STATE: &str = "routes-v1.json";
const WRITE_AHEAD: &str = "transition-v1.pending";
const LOCK: &str = "writer.lock";
const CARRIER: &str = "carrier.lock";
#[cfg(feature = "onion")]
const SUPERSEDED: &str = "superseded-v1";
const MAX_STATE: u64 = 2 * 1024 * 1024;

/// Canonical pin owner initialized by trusted enrollment. Connecting through
/// a managed carrier reads this store before admitting a physical route.
pub struct RoutePinStore {
    root: PathBuf,
    dir: File,
    lock: File,
    carrier: File,
    enrollment: RolloverEnrollment,
    observed: Mutex<Option<PinCheckpoint>>,
    uncertain: AtomicBool,
}

/// Retain this checkpoint in an independent trusted store when preserving a
/// rollback floor across restoration of this directory or another process.
/// It contains no secrets, and carries no ability to change a route.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinCheckpoint {
    root: Digest,
    commitment: Digest,
}

impl PinCheckpoint {
    /// Public checkpoint bytes for a platform-owned independent retention store.
    #[must_use]
    pub fn retained_bytes(self) -> [u8; 64] {
        let mut bytes = [0; 64];
        bytes[..32].copy_from_slice(&self.root);
        bytes[32..].copy_from_slice(&self.commitment);
        bytes
    }

    /// Decode a previously retained commitment. Opening the signed journal
    /// verifies both this checkpoint and its exact enrolled root.
    #[must_use]
    pub fn from_retained_bytes(bytes: [u8; 64]) -> Self {
        let mut root = [0; 32];
        let mut commitment = [0; 32];
        root.copy_from_slice(&bytes[..32]);
        commitment.copy_from_slice(&bytes[32..]);
        Self { root, commitment }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u16,
    root: Digest,
    #[serde(default, skip_serializing_if = "DecisionArchive::is_empty")]
    archive: DecisionArchive,
    history: Vec<Completed>,
    pending: Option<SignedOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    internal_stage: Option<harw_protocol::onion_rollover::CandidateResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<Vec<Completed>>,
    #[serde(default, skip_serializing_if = "DecisionArchive::is_empty")]
    recovery_archive: DecisionArchive,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Completed {
    offer: SignedOffer,
    decision: SignedDecision,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteAhead {
    root: Digest,
    before: Digest,
    after: Digest,
}

impl RoutePinStore {
    /// A new role directory is created exclusively. Existing state, including
    /// incomplete provisioning, is never initialized again by this operation.
    pub fn provision(root: &Path, enrollment: RolloverEnrollment) -> Result<Self> {
        if !root.is_absolute() || enrollment.minimum_observed.get() != enrollment.root.generation {
            return Err(RolloverError::Scope);
        }
        let parent = Path::new(root.parent().ok_or(RolloverError::Storage)?);
        let name = Path::new(root.file_name().ok_or(RolloverError::Storage)?);
        let parent = File::from(open_dir_nofollow(parent).map_err(|_| RolloverError::Storage)?);
        ensure_owned_directory(&parent).map_err(|_| RolloverError::Storage)?;
        if !mkdir_at(parent.as_fd(), name, 0o700).map_err(|_| RolloverError::Storage)? {
            return Err(RolloverError::Conflict);
        }
        let dir = open_dir_at(parent.as_fd(), name).map_err(|_| RolloverError::Storage)?;
        let store = Self::handles(root, dir, enrollment, None, true)?;
        {
            let _guard = store.lock()?;
            store.lock.sync_all().map_err(|_| RolloverError::Storage)?;
            store
                .carrier
                .sync_all()
                .map_err(|_| RolloverError::Storage)?;
            let initial = Document {
                version: 1,
                root: store.enrollment.root_digest,
                archive: DecisionArchive::default(),
                history: Vec::new(),
                pending: None,
                internal_stage: None,
                recovery: None,
                recovery_archive: DecisionArchive::default(),
            };
            store.write(STATE, &encode(&initial)?)?;
            parent
                .sync_all()
                .map_err(|_| RolloverError::OutcomeUncertain)?;
        }
        store.current()?;
        Ok(store)
    }

    /// The caller's independently retained trusted checkpoint must appear in
    /// this signed chain. A divergent or older restored image is refused.
    /// Open does not clear an interrupted writer marker.
    pub fn open(
        root: &Path,
        enrollment: RolloverEnrollment,
        retained: PinCheckpoint,
    ) -> Result<Self> {
        if !root.is_absolute() {
            return Err(RolloverError::Storage);
        }
        let dir = File::from(open_dir_nofollow(root).map_err(|_| RolloverError::Storage)?);
        let store = Self::handles(root, dir, enrollment, Some(retained), false)?;
        {
            let _guard = store.lock()?;
            let (_, _, snapshot) = store.load()?;
            if store.read_marker()?.is_none() {
                store.remember(&snapshot)?;
            }
        }
        Ok(store)
    }

    pub fn current(&self) -> Result<PinSnapshot> {
        let _guard = self.lock()?;
        self.require_clean()?;
        let (_, _, snapshot) = self.load()?;
        self.remember(&snapshot)?;
        Ok(snapshot)
    }

    /// Clear a write-ahead marker only when the actual durable image is the
    /// exact originally staged before/after record. No transition or network
    /// effect is retried, and checksum mismatch leaves the role fail-closed.
    pub fn reconcile(&self) -> Result<PinSnapshot> {
        let _guard = self.lock()?;
        let (_, bytes, snapshot) = self.load()?;
        if let Some(marker) = self.read_marker()? {
            let current = digest(&bytes);
            if marker.root != self.enrollment.root_digest
                || (current != marker.before && current != marker.after)
            {
                return Err(RolloverError::OutcomeUncertain);
            }
            let file = self.file(STATE)?.ok_or(RolloverError::Storage)?;
            file.sync_all()
                .map_err(|_| RolloverError::OutcomeUncertain)?;
            self.dir
                .sync_all()
                .map_err(|_| RolloverError::OutcomeUncertain)?;
            self.clear_marker()?;
        } else if self.uncertain.load(Ordering::Acquire) {
            self.dir
                .sync_all()
                .map_err(|_| RolloverError::OutcomeUncertain)?;
        }
        self.remember(&snapshot)?;
        self.uncertain.store(false, Ordering::Release);
        Ok(snapshot)
    }

    /// Stage one signed next reservation by CAS. The current primary route
    /// remains intact, including after a later signed abort.
    pub fn stage(&self, expected: PinRevision, offer: SignedOffer) -> Result<PinSnapshot> {
        self.stage_at(expected, offer, now_ms()?)
    }

    pub(super) fn stage_at(
        &self,
        expected: PinRevision,
        offer: SignedOffer,
        now_ms: u64,
    ) -> Result<PinSnapshot> {
        self.edit(
            expected,
            |document, _| {
                if document.history.len() >= HISTORY_LIMIT {
                    return Err(RolloverError::Capacity);
                }
                self.enrollment.verify_offer(&offer)?;
                if !offer.offer.is_live(now_ms) {
                    return Err(RolloverError::Expired);
                }
                if let Some(current) = &document.pending {
                    return if current.offer == offer.offer {
                        Ok(())
                    } else {
                        Err(RolloverError::Conflict)
                    };
                }
                document.pending = Some(offer);
                Ok(())
            },
            |_| Ok(()),
        )
    }

    /// Catch up from a signed commit that was decided while its exact offer
    /// was live. The original route remains active until fresh candidate proof.
    #[cfg(feature = "onion")]
    pub(crate) fn stage_committed(
        &self,
        expected: PinRevision,
        offer: SignedOffer,
        decision: &SignedDecision,
    ) -> Result<PinSnapshot> {
        if !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
            return Err(RolloverError::Invalid);
        }
        self.enrollment.verify_decision(&offer, decision)?;
        check_decision_time(decision, now_ms()?)?;
        self.stage_at(expected, offer, decision.decision.decided_at_ms)
    }

    /// Close an exact staged reservation without granting its candidate a
    /// route. Its signed id, generation and locator remain consumed.
    pub fn abort(&self, expected: PinRevision, decision: SignedDecision) -> Result<PinSnapshot> {
        self.abort_at(expected, decision, now_ms()?)
    }

    pub(super) fn abort_at(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        now_ms: u64,
    ) -> Result<PinSnapshot> {
        if !matches!(decision.decision.kind, DecisionKind::Abort) {
            return Err(RolloverError::Invalid);
        }
        self.finish(expected, decision, now_ms, |_| Ok(()))
    }

    /// Recover missed signed cancellations in order. A committed generation
    /// requires the separate live-proof path before becoming the primary.
    pub fn replay_aborted(
        &self,
        expected: PinRevision,
        chain: &[(SignedOffer, SignedDecision)],
    ) -> Result<PinSnapshot> {
        self.replay_aborted_at(expected, chain, now_ms()?)
    }

    pub(super) fn replay_aborted_at(
        &self,
        expected: PinRevision,
        chain: &[(SignedOffer, SignedDecision)],
        now_ms: u64,
    ) -> Result<PinSnapshot> {
        self.edit(
            expected,
            |document, _| {
                if chain.len() > HISTORY_LIMIT - document.history.len() {
                    return Err(RolloverError::Capacity);
                }
                for (offer, decision) in chain {
                    if !matches!(decision.decision.kind, DecisionKind::Abort) {
                        return Err(RolloverError::Invalid);
                    }
                    if decision.decision.decided_at_ms > now_ms {
                        return Err(RolloverError::Expired);
                    }
                    if document
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.offer != offer.offer)
                    {
                        return Err(RolloverError::Conflict);
                    }
                    if document.pending.is_some() {
                        self.enrollment.verify_offer(offer)?;
                    }
                    let offer = document.pending.take().unwrap_or_else(|| offer.clone());
                    document.internal_stage = None;
                    document.history.push(Completed {
                        offer,
                        decision: decision.clone(),
                    });
                }
                Ok(())
            },
            |_| Ok(()),
        )
    }

    /// Validate independently supplied history before any route write or dial.
    /// A longer chain may extend a pending plan through its exact signed prefix.
    #[cfg(feature = "onion")]
    pub(crate) fn recovery_suffix<'a>(
        &self,
        expected: PinRevision,
        chain: &'a [(SignedOffer, SignedDecision)],
    ) -> Result<&'a [(SignedOffer, SignedDecision)]> {
        if chain.len() > HISTORY_LIMIT {
            return Err(RolloverError::Capacity);
        }
        let _guard = self.lock()?;
        self.require_clean()?;
        let (mut document, _, current) = self.load()?;
        if current.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let now = now_ms()?;
        for (offer, decision) in chain {
            self.enrollment.verify_offer(offer)?;
            self.enrollment.verify_decision(offer, decision)?;
            check_decision_time(decision, now)?;
        }

        let mut suffix = chain;
        if let Some((first_offer, first_decision)) = chain.first()
            && let Some(start) = document
                .history
                .iter()
                .position(|known| &known.offer == first_offer && &known.decision == first_decision)
        {
            for known in &document.history[start..] {
                let Some(((offer, decision), rest)) = suffix.split_first() else {
                    return Ok(&[]);
                };
                if &known.offer != offer || &known.decision != decision {
                    return Err(RolloverError::Conflict);
                }
                suffix = rest;
            }
        }
        if suffix.len() > HISTORY_LIMIT - document.history.len() {
            return Err(RolloverError::Capacity);
        }
        if let Some(recovery) = document.recovery.as_ref() {
            if !matches_recovery_overlap(recovery, suffix) {
                return Err(RolloverError::Conflict);
            }
            if suffix.len() <= recovery.len() {
                return Ok(&[]);
            }
            document.recovery = Some(recovery_rows(suffix));
        } else {
            for (offer, decision) in suffix {
                let pending = document.pending.take();
                document.internal_stage = None;
                if pending
                    .as_ref()
                    .is_some_and(|known| known.offer != offer.offer)
                {
                    return Err(RolloverError::Conflict);
                }
                document.history.push(Completed {
                    offer: pending.unwrap_or_else(|| offer.clone()),
                    decision: decision.clone(),
                });
            }
        }
        // Validate the full plan without publishing pages during preview.
        // The revision of this temporary in-memory image is never exposed.
        self.verify(&document, &[])?;
        Ok(suffix)
    }

    #[cfg(feature = "onion")]
    pub(crate) fn stage_recovery(
        &self,
        expected: PinRevision,
        suffix: &[(SignedOffer, SignedDecision)],
        fence: impl FnOnce(),
    ) -> Result<PinSnapshot> {
        let now = now_ms()?;
        self.edit_recovery(
            expected,
            true,
            |document, _| {
                if document.recovery.as_ref().is_some_and(|recovery| {
                    suffix.len() < recovery.len() || !matches_recovery_overlap(recovery, suffix)
                }) {
                    return Err(RolloverError::Conflict);
                }
                if suffix.len() > HISTORY_LIMIT - document.history.len() {
                    return Err(RolloverError::Capacity);
                }
                for (offer, decision) in suffix {
                    self.enrollment.verify_offer(offer)?;
                    self.enrollment.verify_decision(offer, decision)?;
                    check_decision_time(decision, now)?;
                }
                document.recovery = Some(recovery_rows(suffix));
                Ok(())
            },
            |_| {
                fence();
                Ok(())
            },
        )
    }

    #[cfg(feature = "onion")]
    pub(crate) fn recovery_transition(
        &self,
        expected: PinRevision,
    ) -> Result<(SignedOffer, SignedDecision)> {
        let _guard = self.lock()?;
        self.require_clean()?;
        let (document, _, current) = self.load()?;
        if current.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let recovery = document.recovery.ok_or(RolloverError::Stale)?;
        recovery
            .into_iter()
            .rev()
            .find(|row| matches!(row.decision.decision.kind, DecisionKind::Commit { .. }))
            .map(|row| (row.offer, row.decision))
            .ok_or(RolloverError::Invalid)
    }

    #[cfg(feature = "onion")]
    pub(crate) fn finish_recovery(
        &self,
        expected: PinRevision,
        proof: crate::connector::rollover::ClientCommitProof,
        check_checkpoint: impl FnOnce(PinCheckpoint) -> Result<()>,
        fence: impl FnOnce() -> Result<()>,
    ) -> Result<PinSnapshot> {
        if self.enrollment.scope().plane != harw_protocol::onion_rollover::RolloverPlane::Client {
            return Err(RolloverError::Scope);
        }
        let (offer, decision) = self.recovery_transition(expected)?;
        let offer = offer.offer.commitment()?;
        let decision = decision.decision.commitment()?;
        self.finish_recovery_plan(expected, |previous| {
            check_checkpoint(previous.checkpoint())?;
            proof.require_live(self.enrollment.root_digest, expected, offer, decision)?;
            fence()
        })
    }

    /// Internal routes require a fresh ServiceHandshake and a live proof
    /// on the verified final candidate. The signed journal alone is not a
    /// route grant, even when it contains a completed recovery plan.
    pub(crate) fn finish_internal_recovery(
        &self,
        expected: PinRevision,
        proof: crate::internal_probe::rollover::InternalCommitProof<'_>,
        check_checkpoint: impl FnOnce(PinCheckpoint) -> Result<()>,
    ) -> Result<PinSnapshot> {
        if self.enrollment.scope().plane != harw_protocol::onion_rollover::RolloverPlane::Internal {
            return Err(RolloverError::Scope);
        }
        let (offer, decision) = self.recovery_transition(expected)?;
        let offer = offer.offer.commitment()?;
        let decision = decision.decision.commitment()?;
        self.finish_recovery_plan(expected, |previous| {
            check_checkpoint(previous.checkpoint())?;
            proof.require_live(self.enrollment.root_digest, expected, offer, decision)
        })
    }

    pub(crate) fn last_internal_commit(
        &self,
        expected: PinRevision,
    ) -> Result<(SignedOffer, SignedDecision)> {
        let _guard = self.lock()?;
        self.require_clean()?;
        let (doc, _, snapshot) = self.load()?;
        if snapshot.revision != expected || snapshot.is_recovering() || snapshot.pending.is_some() {
            return Err(RolloverError::Stale);
        }
        doc.history
            .into_iter()
            .rev()
            .find(|row| matches!(row.decision.decision.kind, DecisionKind::Commit { .. }))
            .map(|row| (row.offer, row.decision))
            .ok_or(RolloverError::Stale)
    }

    /// Preserve the original stage challenge before posting. Recovery may
    /// read that receipt or the signed Commit, never post a different proof.
    pub(crate) fn retain_internal_probe(
        &self,
        expected: PinRevision,
        response: harw_protocol::onion_rollover::CandidateResponse,
    ) -> Result<PinSnapshot> {
        self.edit(
            expected,
            |doc, _| {
                if doc.internal_stage.is_some() {
                    return Err(RolloverError::Conflict);
                }
                doc.internal_stage = Some(response);
                Ok(())
            },
            |_| Ok(()),
        )
    }

    #[cfg(feature = "onion")]
    fn finish_recovery_plan(
        &self,
        expected: PinRevision,
        before_write: impl FnOnce(&PinSnapshot) -> Result<()>,
    ) -> Result<PinSnapshot> {
        self.edit_recovery(
            expected,
            true,
            |document, _| install_recovery(document),
            before_write,
        )
    }

    #[cfg(feature = "onion")]
    pub(crate) fn commit(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        proof: crate::connector::rollover::ClientCommitProof,
        check_checkpoint: impl FnOnce(PinCheckpoint) -> Result<()>,
        fence: impl FnOnce() -> Result<()>,
    ) -> Result<PinSnapshot> {
        if !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
            return Err(RolloverError::Invalid);
        }
        let offer = decision.decision.offer_digest;
        let record = decision.decision.commitment()?;
        self.finish(expected, decision, now_ms()?, |previous| {
            check_checkpoint(previous.checkpoint())?;
            proof.require_live(self.enrollment.root_digest, expected, offer, record)?;
            fence()
        })
    }

    #[cfg(feature = "onion")]
    pub(crate) fn enrollment(&self) -> &RolloverEnrollment {
        &self.enrollment
    }

    #[cfg(feature = "onion")]
    pub(crate) fn pending_commit(
        &self,
        expected: PinRevision,
        decision: &SignedDecision,
    ) -> Result<SignedOffer> {
        if !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
            return Err(RolloverError::Invalid);
        }
        let view = self.current()?;
        if view.is_recovering() {
            return Err(RolloverError::RecoveryPending);
        }
        if view.revision != expected {
            return Err(RolloverError::Stale);
        }
        let offer = view.pending.ok_or(RolloverError::Stale)?;
        self.enrollment.verify_decision(&offer, decision)?;
        check_decision_time(decision, now_ms()?)?;
        Ok(offer)
    }

    /// Append one complete signed step of the Fleet Hub address chain. Only a
    /// Fleet Hub enrollment may use it: the Client and Internal commit proofs
    /// stay the sole way to move every other route.
    #[cfg(feature = "onion")]
    pub(super) fn append_decided(
        &self,
        expected: PinRevision,
        offer: SignedOffer,
        decision: SignedDecision,
        now_ms: u64,
        before_write: impl FnOnce(PinCheckpoint) -> Result<()>,
    ) -> Result<PinSnapshot> {
        self.enrollment.require_fleet_hub()?;
        self.edit(
            expected,
            |document, _| {
                if document.history.len() >= HISTORY_LIMIT {
                    return Err(RolloverError::Capacity);
                }
                self.enrollment.verify_offer(&offer)?;
                self.enrollment.verify_decision(&offer, &decision)?;
                check_decision_time(&decision, now_ms)?;
                if document
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.offer != offer.offer)
                {
                    return Err(RolloverError::Conflict);
                }
                let offer = document.pending.take().unwrap_or(offer);
                document.history.push(Completed { offer, decision });
                Ok(())
            },
            |previous| before_write(previous.checkpoint()),
        )
    }

    /// The verified Fleet Hub chain together with the image it was read from.
    #[cfg(feature = "onion")]
    pub(super) fn decided(&self) -> Result<(PinSnapshot, Vec<(SignedOffer, SignedDecision)>)> {
        self.enrollment.require_fleet_hub()?;
        let _guard = self.lock()?;
        self.require_clean()?;
        let (document, _, snapshot) = self.load()?;
        self.remember(&snapshot)?;
        let rows = document.history.into_iter();
        Ok((snapshot, rows.map(|row| (row.offer, row.decision)).collect()))
    }

    /// Name a commit whose address was already replaced, durably and before
    /// that commit is appended. It needs no clearing: the next applied commit
    /// makes another record active.
    #[cfg(feature = "onion")]
    pub(super) fn mark_superseded(&self, record: Digest) -> Result<()> {
        self.enrollment.require_fleet_hub()?;
        let _guard = self.lock()?;
        self.require_clean()?;
        self.write(SUPERSEDED, &record)
    }

    #[cfg(feature = "onion")]
    pub(super) fn superseded(&self) -> Result<Option<Digest>> {
        self.enrollment.require_fleet_hub()?;
        let _guard = self.lock()?;
        self.file(SUPERSEDED)?
            .map(|file| {
                Digest::try_from(read_bounded(file, 32)?.as_slice())
                    .map_err(|_| RolloverError::Invalid)
            })
            .transpose()
    }

    fn finish(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        now_ms: u64,
        before_write: impl FnOnce(&PinSnapshot) -> Result<()>,
    ) -> Result<PinSnapshot> {
        self.edit(
            expected,
            |document, _| {
                let offer = document.pending.take().ok_or(RolloverError::Stale)?;
                document.internal_stage = None;
                self.enrollment.verify_decision(&offer, &decision)?;
                check_decision_time(&decision, now_ms)?;
                document.history.push(Completed { offer, decision });
                Ok(())
            },
            before_write,
        )
    }

    fn edit(
        &self,
        expected: PinRevision,
        change: impl FnOnce(&mut Document, &PinSnapshot) -> Result<()>,
        before_write: impl FnOnce(&PinSnapshot) -> Result<()>,
    ) -> Result<PinSnapshot> {
        self.edit_recovery(expected, false, change, before_write)
    }

    fn edit_recovery(
        &self,
        expected: PinRevision,
        allow_recovery: bool,
        change: impl FnOnce(&mut Document, &PinSnapshot) -> Result<()>,
        before_write: impl FnOnce(&PinSnapshot) -> Result<()>,
    ) -> Result<PinSnapshot> {
        let _guard = self.lock()?;
        self.require_clean()?;
        let (mut document, before, previous) = self.load()?;
        if expected != previous.revision {
            return Err(RolloverError::Stale);
        }
        if document.recovery.is_some() && !allow_recovery {
            return Err(RolloverError::RecoveryPending);
        }
        change(&mut document, &previous)?;
        let mut snapshot = self.verify(&document, &[])?;
        document.archive = DecisionArchive::seal(&self.dir, document.root, &mut document.history)?;
        if let Some(recovery) = document.recovery.as_mut() {
            document.recovery_archive = DecisionArchive::seal(&self.dir, document.root, recovery)?;
        }
        let after = encode(&document)?;
        snapshot.revision = PinRevision(digest(&after));
        if before == after {
            return Ok(snapshot);
        }
        before_write(&previous)?;
        let marker = WriteAhead {
            root: self.enrollment.root_digest,
            before: digest(&before),
            after: digest(&after),
        };
        self.uncertain.store(true, Ordering::Release);
        self.write(WRITE_AHEAD, &encode(&marker)?)
            .map_err(|_| RolloverError::OutcomeUncertain)?;
        self.write(STATE, &after)
            .map_err(|_| RolloverError::OutcomeUncertain)?;
        self.clear_marker()?;
        self.remember(&snapshot)?;
        self.uncertain.store(false, Ordering::Release);
        Ok(snapshot)
    }

    fn write(&self, name: &str, data: &[u8]) -> Result<()> {
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(name),
            data,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            Ok(AtomicWriteOutcome::DurabilityUncertain(_)) => Err(RolloverError::OutcomeUncertain),
            Err(_) => Err(RolloverError::Storage),
        }
    }

    fn clear_marker(&self) -> Result<()> {
        unlink_at(self.dir.as_fd(), Path::new(WRITE_AHEAD))
            .map_err(|_| RolloverError::OutcomeUncertain)?;
        self.dir
            .sync_all()
            .map_err(|_| RolloverError::OutcomeUncertain)
    }

    fn require_clean(&self) -> Result<()> {
        if self.uncertain.load(Ordering::Acquire) || self.read_marker()?.is_some() {
            return Err(RolloverError::OutcomeUncertain);
        }
        Ok(())
    }

    fn read_marker(&self) -> Result<Option<WriteAhead>> {
        self.file(WRITE_AHEAD)?
            .map(|file| {
                let bytes = read_bounded(file, 512)?;
                serde_json::from_slice(&bytes).map_err(|_| RolloverError::OutcomeUncertain)
            })
            .transpose()
    }

    fn load(&self) -> Result<(Document, Vec<u8>, PinSnapshot)> {
        let file = self.file(STATE)?.ok_or(RolloverError::Storage)?;
        let contents = read_bounded(file, MAX_STATE)?;
        let mut document: Document =
            serde_json::from_slice(&contents).map_err(|_| RolloverError::Invalid)?;
        if encode(&document)? != contents || document.root != self.enrollment.root_digest {
            return Err(RolloverError::Invalid);
        }
        std::mem::take(&mut document.archive).restore(
            &self.dir,
            document.root,
            &mut document.history,
        )?;
        if let Some(recovery) = document.recovery.as_mut() {
            std::mem::take(&mut document.recovery_archive).restore(
                &self.dir,
                document.root,
                recovery,
            )?;
        } else if !document.recovery_archive.is_empty() {
            return Err(RolloverError::Invalid);
        }
        let view = self.verify(&document, &contents)?;
        Ok((document, contents, view))
    }

    fn verify(&self, doc: &Document, contents: &[u8]) -> Result<PinSnapshot> {
        let retained = *self.observed.lock().map_err(|_| RolloverError::Storage)?;
        let enrollment = &self.enrollment;
        if doc.version != 1
            || doc.root != enrollment.root_digest
            || doc.history.len() > HISTORY_LIMIT
        {
            return Err(RolloverError::Scope);
        }
        let mut replay = Replay::new(enrollment)?;
        let mut retains = retained.is_none_or(|value| value == replay.checkpoint());
        let mut commits = 0;
        let mut completed = vec![(replay.checkpoint(), commits)];
        #[cfg(all(feature = "onion", feature = "terminal"))]
        let mut committed_records = vec![replay.record];
        #[cfg(feature = "onion")]
        let mut committed = None;
        #[cfg(feature = "onion")]
        let mut committed_drain_until_ms = None;
        for row in &doc.history {
            replay.reserve(enrollment, &row.offer)?;
            retains |= retained.is_some_and(|value| value == replay.checkpoint());
            replay.decide(enrollment, &row.offer, &row.decision)?;
            if matches!(row.decision.decision.kind, DecisionKind::Commit { .. }) {
                commits += 1;
                #[cfg(all(feature = "onion", feature = "terminal"))]
                committed_records.push(replay.record);
            }
            #[cfg(feature = "onion")]
            if let DecisionKind::Commit { drain_until_ms } = row.decision.decision.kind {
                committed_drain_until_ms = Some(drain_until_ms);
                committed = Some(
                    harw_protocol::onion_rollover::CommittedAck::from_transition(
                        &row.offer.offer,
                        &row.decision.decision,
                        enrollment.root_digest,
                    )?,
                );
            }
            retains |= retained.is_some_and(|value| value == replay.checkpoint());
            completed.push((replay.checkpoint(), commits));
        }
        let mut forecast = doc.recovery.as_ref().map(|_| replay.clone());
        if let Some(pending) = &doc.pending {
            replay.reserve(enrollment, pending)?;
        }
        if let Some(proof) = &doc.internal_stage {
            let offer = &doc.pending.as_ref().ok_or(RolloverError::Invalid)?.offer;
            let challenge = &proof.challenge;
            if enrollment.scope.plane != harw_protocol::onion_rollover::RolloverPlane::Internal
                || challenge.version != harw_protocol::onion_rollover::VERSION
                || challenge.scope != enrollment.scope
                || challenge.offer_digest != offer.commitment()?
                || challenge.candidate != offer.candidate
                || challenge.rotation_id != offer.rotation_id
                || challenge.probe_nonce != offer.probe_nonce
                || challenge.staged_checkpoint != offer.staged_checkpoint(enrollment.root_digest)?
                || challenge.challenge == [0; 32]
                || proof.publication_generation == 0
            {
                return Err(RolloverError::Invalid);
            }
        }
        retains |= retained.is_some_and(|value| value == replay.checkpoint());
        if !retains && let Some(floor) = retained {
            retains = retains_installed_recovery(&completed, floor);
        }
        let mut checkpoint = replay.checkpoint();
        let mut high_water = replay.high_water;
        if let Some((recovery, forecast)) = doc.recovery.as_ref().zip(forecast.as_mut()) {
            if recovery.len() > HISTORY_LIMIT - doc.history.len()
                || doc.pending.as_ref().is_some_and(|pending| {
                    recovery
                        .first()
                        .is_none_or(|first| first.offer.offer != pending.offer)
                })
            {
                return Err(RolloverError::Invalid);
            }
            let before = forecast.checkpoint();
            let mut has_commit = false;
            for row in recovery {
                forecast.reserve(enrollment, &row.offer)?;
                forecast.decide(enrollment, &row.offer, &row.decision)?;
                has_commit |= matches!(row.decision.decision.kind, DecisionKind::Commit { .. });
                if has_commit {
                    // After an extension reaches disk, the external owner may
                    // still retain the previous plan's exact prefix checkpoint.
                    checkpoint = recovery_checkpoint(before, forecast.checkpoint());
                    retains |= retained == Some(checkpoint);
                }
            }
            if !has_commit {
                return Err(RolloverError::Invalid);
            }
            high_water = forecast.high_water;
        }
        if !retains || high_water < enrollment.minimum_observed {
            return Err(RolloverError::Stale);
        }
        Ok(PinSnapshot {
            revision: PinRevision(digest(contents)),
            active: replay.active,
            active_record: replay.record,
            #[cfg(all(feature = "onion", feature = "terminal"))]
            committed_records,
            lineage: replay.lineage,
            high_water,
            pending: doc.pending.clone(),
            internal_stage: doc.internal_stage.clone(),
            recovering: doc.recovery.is_some(),
            #[cfg(feature = "onion")]
            committed,
            #[cfg(feature = "onion")]
            committed_drain_until_ms,
            checkpoint,
        })
    }

    fn remember(&self, snapshot: &PinSnapshot) -> Result<()> {
        *self.observed.lock().map_err(|_| RolloverError::Storage)? = Some(snapshot.checkpoint);
        Ok(())
    }

    fn handles(
        root: &Path,
        dir: File,
        enrollment: RolloverEnrollment,
        retained: Option<PinCheckpoint>,
        create: bool,
    ) -> Result<Self> {
        ensure_owned_directory(&dir).map_err(|_| RolloverError::Storage)?;
        if dir.metadata().map_err(|_| RolloverError::Storage)?.mode() & 0o077 != 0 {
            return Err(RolloverError::Storage);
        }
        let mode = if create {
            OpenMode {
                read: true,
                ..OpenMode::write_create_new(0o600)
            }
        } else {
            OpenMode::read_write()
        };
        let lock =
            open_beneath(dir.as_fd(), Path::new(LOCK), mode).map_err(|_| RolloverError::Storage)?;
        ensure_private_regular(&lock).map_err(|_| RolloverError::Storage)?;
        let carrier = open_beneath(dir.as_fd(), Path::new(CARRIER), mode)
            .map_err(|_| RolloverError::Storage)?;
        ensure_private_regular(&carrier).map_err(|_| RolloverError::Storage)?;
        Ok(Self {
            dir,
            root: root.into(),
            lock,
            carrier,
            enrollment,
            observed: Mutex::new(retained),
            uncertain: AtomicBool::new(false),
        })
    }

    #[cfg(feature = "onion")]
    pub(crate) fn lease_carrier_snapshot(&self, reconcile: bool) -> Result<(File, PinSnapshot)> {
        let lease = self.lease_carrier()?;
        // A competing mount must fail before clearing an uncertain write.
        let snapshot = if reconcile {
            self.reconcile()?
        } else {
            self.current()?
        };
        Ok((lease, snapshot))
    }

    #[cfg(feature = "onion")]
    pub(crate) fn lease_carrier(&self) -> Result<File> {
        let _guard = self.lock()?;
        // An exclusive flock requires a writable descriptor on some mounts.
        let lease = open_beneath(self.dir.as_fd(), Path::new(CARRIER), OpenMode::read_write())
            .map_err(|_| RolloverError::Storage)?;
        ensure_private_regular(&lease).map_err(|_| RolloverError::Storage)?;
        if !same_file_at(self.dir.as_fd(), Path::new(CARRIER), &lease)
            .map_err(|_| RolloverError::Storage)?
            || !same_file_at(self.dir.as_fd(), Path::new(CARRIER), &self.carrier)
                .map_err(|_| RolloverError::Storage)?
        {
            return Err(RolloverError::Storage);
        }
        lease.try_lock().map_err(|_| RolloverError::Conflict)?;
        Ok(lease)
    }

    fn lock(&self) -> Result<File> {
        let current =
            File::from(open_dir_nofollow(&self.root).map_err(|_| RolloverError::Storage)?);
        let found = current.metadata().map_err(|_| RolloverError::Storage)?;
        let prior = self.dir.metadata().map_err(|_| RolloverError::Storage)?;
        if found.ino() != prior.ino() || found.dev() != prior.dev() || found.mode() & 0o077 != 0 {
            return Err(RolloverError::Storage);
        }
        let lock = open_beneath(self.dir.as_fd(), Path::new(LOCK), OpenMode::read_write())
            .map_err(|_| RolloverError::Storage)?;
        ensure_private_regular(&lock).map_err(|_| RolloverError::Storage)?;
        lock.try_lock().map_err(|_| RolloverError::Conflict)?;
        if !same_file_at(self.dir.as_fd(), Path::new(LOCK), &self.lock)
            .map_err(|_| RolloverError::Storage)?
            || !same_file_at(self.dir.as_fd(), Path::new(LOCK), &lock)
                .map_err(|_| RolloverError::Storage)?
            || !same_file_at(self.dir.as_fd(), Path::new(CARRIER), &self.carrier)
                .map_err(|_| RolloverError::Storage)?
        {
            return Err(RolloverError::Storage);
        }
        Ok(lock)
    }

    fn file(&self, name: &str) -> Result<Option<File>> {
        match open_beneath(self.dir.as_fd(), Path::new(name), OpenMode::read_only()) {
            Ok(file) => {
                ensure_private_regular(&file).map_err(|_| RolloverError::Storage)?;
                Ok(Some(file))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(RolloverError::Storage),
        }
    }
}

#[cfg(feature = "onion")]
fn matches_recovery_overlap(
    recovery: &[Completed],
    chain: &[(SignedOffer, SignedDecision)],
) -> bool {
    recovery
        .iter()
        .zip(chain)
        .all(|(stored, (offer, decision))| &stored.offer == offer && &stored.decision == decision)
}

#[cfg(feature = "onion")]
fn recovery_rows(chain: &[(SignedOffer, SignedDecision)]) -> Vec<Completed> {
    chain
        .iter()
        .map(|(offer, decision)| Completed {
            offer: offer.clone(),
            decision: decision.clone(),
        })
        .collect()
}

#[cfg(feature = "onion")]
fn install_recovery(document: &mut Document) -> Result<()> {
    document.internal_stage = None;
    let recovery = document.recovery.take().ok_or(RolloverError::Stale)?;
    document.pending = None;
    document.history.extend(recovery);
    Ok(())
}

fn recovery_checkpoint(before: PinCheckpoint, after: PinCheckpoint) -> PinCheckpoint {
    let mut transcript = b"harw:onion-rollover:recovery-checkpoint:v1\0".to_vec();
    transcript.extend(before.retained_bytes());
    transcript.extend(after.retained_bytes());
    PinCheckpoint {
        root: before.root,
        commitment: digest(&transcript),
    }
}

fn retains_installed_recovery(completed: &[(PinCheckpoint, usize)], floor: PinCheckpoint) -> bool {
    completed
        .iter()
        .enumerate()
        .any(|(start, &(before, before_commits))| {
            completed[start + 1..]
                .iter()
                .any(|&(after, after_commits)| {
                    after_commits > before_commits && recovery_checkpoint(before, after) == floor
                })
        })
}

fn check_decision_time(decision: &SignedDecision, now_ms: u64) -> Result<()> {
    if decision.decision.decided_at_ms > now_ms {
        return Err(RolloverError::Expired);
    }
    Ok(())
}

#[derive(Clone)]
struct Replay {
    root: Digest,
    active: LocatorVersion,
    record: Digest,
    lineage: Digest,
    high_water: LocatorGeneration,
    decision_epoch: u64,
    reservations: HashSet<[u8; 16]>,
    hosts: HashSet<String>,
    pending: Option<Digest>,
}

impl Replay {
    fn new(enrollment: &RolloverEnrollment) -> Result<Self> {
        let active = locator(&enrollment.root)?;
        let root = enrollment.root_digest;
        Ok(Self {
            root,
            record: root,
            lineage: root,
            high_water: enrollment.genesis_high_water,
            decision_epoch: 0,
            reservations: HashSet::new(),
            hosts: HashSet::from([active.locator().host().to_owned()]),
            active,
            pending: None,
        })
    }

    fn reserve(&mut self, enrollment: &RolloverEnrollment, signed: &SignedOffer) -> Result<()> {
        enrollment.verify_offer(signed)?;
        let offer = &signed.offer;
        let candidate = locator(&offer.candidate)?;
        if locator(&offer.prior)? != self.active
            || offer.prior_record != self.record
            || offer.prior_high_water != self.high_water.get()
            || offer.prior_lineage != self.lineage
            || self.high_water.next().ok() != Some(candidate.generation())
        {
            return Err(RolloverError::Stale);
        }
        if !self.reservations.insert(offer.rotation_id)
            || !self.hosts.insert(candidate.locator().host().into())
        {
            return Err(RolloverError::Conflict);
        }
        self.high_water = candidate.generation();
        self.pending = Some(offer.commitment()?);
        Ok(())
    }

    fn decide(
        &mut self,
        enrollment: &RolloverEnrollment,
        offer: &SignedOffer,
        decision: &SignedDecision,
    ) -> Result<()> {
        enrollment.verify_decision(offer, decision)?;
        if self.pending != Some(decision.decision.offer_digest)
            || decision.decision.decision_epoch <= self.decision_epoch
        {
            return Err(RolloverError::Stale);
        }
        self.lineage = decision.decision.commitment()?;
        self.decision_epoch = decision.decision.decision_epoch;
        if matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
            self.active = locator(&offer.offer.candidate)?;
            self.record = self.lineage;
        }
        self.pending = None;
        Ok(())
    }

    fn checkpoint(&self) -> PinCheckpoint {
        PinCheckpoint {
            root: self.root,
            commitment: harw_protocol::onion_rollover::pin_checkpoint(
                self.root,
                self.record,
                self.lineage,
                self.high_water.get(),
                self.pending,
            ),
        }
    }
}

/// The committed physical routes of one independently enrolled Client
/// lineage. It contains no recipient credentials or route activation handle.
pub struct VerifiedHubClientHistory {
    client_scope: RouteScope,
    authority_key: Digest,
    committed: Vec<(Digest, RouteVersion)>,
}

impl VerifiedHubClientHistory {
    /// Verify that the retained floor is an actual committed predecessor of
    /// the chain. An aborted or pending candidate is never in this history.
    pub fn contains(
        &self,
        scope: &HubObserverScope,
        checkpoint: &HubObserverCheckpoint,
    ) -> Result<()> {
        self.check_scope(scope, checkpoint)?;
        if self.committed.iter().any(|(record, route)| {
            *record == checkpoint.client_record && route == &checkpoint.owner_route
        }) {
            Ok(())
        } else {
            Err(RolloverError::Stale)
        }
    }

    /// Verify that the observer names the exact latest committed Client route.
    pub fn matches_latest(
        &self,
        scope: &HubObserverScope,
        checkpoint: &HubObserverCheckpoint,
    ) -> Result<()> {
        self.check_scope(scope, checkpoint)?;
        if self.committed.last().is_some_and(|(record, route)| {
            *record == checkpoint.client_record && route == &checkpoint.owner_route
        }) {
            Ok(())
        } else {
            Err(RolloverError::Stale)
        }
    }

    /// The enrolled genesis route while the verified chain carries no signed
    /// Commit. Aborts and pending offers leave it active.
    pub fn uncommitted_genesis(&self) -> Option<(Digest, &RouteVersion)> {
        match self.committed.as_slice() {
            [(record, route)] if route.generation == 1 => Some((*record, route)),
            _ => None,
        }
    }

    /// Decision digest of the first signed Commit in the verified chain.
    pub fn first_commit(&self) -> Option<Digest> {
        self.committed.get(1).map(|(record, _)| *record)
    }

    fn check_scope(
        &self,
        scope: &HubObserverScope,
        checkpoint: &HubObserverCheckpoint,
    ) -> Result<()> {
        scope.matches_client(&self.client_scope, self.authority_key)?;
        checkpoint.transcript(scope)?;
        Ok(())
    }
}

impl RolloverEnrollment {
    /// Verify a bounded controller journal, including a possible reservation,
    /// without installing any pins or accepting an uncommitted locator. The
    /// active record stays on the last Commit across any number of Aborts.
    pub fn verify_client_publication<'a>(
        &self,
        history: impl IntoIterator<Item = (&'a SignedOffer, &'a SignedDecision)>,
        pending: Option<&SignedOffer>,
    ) -> Result<(Digest, RouteVersion)> {
        let now = now_ms()?;
        let mut replay = Replay::new(self)?;
        let mut active = self.root.clone();
        for (index, (offer, decision)) in history.into_iter().enumerate() {
            if index >= HISTORY_LIMIT {
                return Err(RolloverError::Capacity);
            }
            check_decision_time(decision, now)?;
            replay.reserve(self, offer)?;
            replay.decide(self, offer, decision)?;
            if matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
                active.clone_from(&offer.offer.candidate);
            }
        }
        if let Some(offer) = pending {
            replay.reserve(self, offer)?;
        }
        if replay.active.generation() < self.minimum_observed {
            return Err(RolloverError::Stale);
        }
        Ok((replay.record, active))
    }

    /// Read-only signed replay for a separate Hub observer. The Client
    /// enrollment contributes public trust only. No recipient carrier,
    /// durable Client writes, receipts or candidate dials are used.
    ///
    /// The bundle must start at the independently enrolled genesis.
    pub fn verify_hub_observer_history(
        &self,
        bundle: Option<&RecoveryBundle>,
    ) -> Result<VerifiedHubClientHistory> {
        let mut replay = Replay::new(self)?;
        let mut committed = vec![(self.root_digest, self.root.clone())];
        if let Some(bundle) = bundle {
            let now = now_ms()?;
            for (offer, decision) in bundle.transitions() {
                check_decision_time(decision, now)?;
                replay.reserve(self, offer)?;
                replay.decide(self, offer, decision)?;
                if matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
                    committed.push((replay.record, offer.offer.candidate.clone()));
                }
            }
        }
        if replay.active.generation() < self.minimum_observed {
            return Err(RolloverError::Stale);
        }
        Ok(VerifiedHubClientHistory {
            client_scope: self.scope.clone(),
            authority_key: self.authority.fingerprint,
            committed,
        })
    }
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(|_| RolloverError::Invalid)?;
    if bytes.len() as u64 > MAX_STATE {
        return Err(RolloverError::Capacity);
    }
    Ok(bytes)
}

fn read_bounded(file: File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RolloverError::Storage)?;
    if bytes.len() as u64 > limit {
        return Err(RolloverError::Capacity);
    }
    Ok(bytes)
}

#[cfg(all(test, feature = "onion"))]
mod recovery_tests {
    use super::*;
    use crate::rollover::tests::{TestResult, fixture, sign, signed_offer};
    use harw_protocol::onion_rollover::RouteDecision;

    const INTERMEDIATE: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const TERMINAL: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";

    fn signed_commit(
        offer: &SignedOffer,
        signer: &aws_lc_rs::signature::PqdsaKeyPair,
    ) -> TestResult<SignedDecision> {
        let decided_at_ms = offer.offer.not_before_ms + 25;
        let decision = RouteDecision {
            version: offer.offer.version,
            offer_digest: offer.offer.commitment()?,
            rotation_id: offer.offer.rotation_id,
            candidate_generation: offer.offer.candidate.generation,
            decided_at_ms,
            decision_epoch: offer.offer.candidate.generation,
            kind: DecisionKind::Commit {
                drain_until_ms: decided_at_ms + 25,
            },
        };
        Ok(SignedDecision {
            signature: sign(signer, &decision.transcript()?)?,
            decision,
        })
    }

    #[test]
    fn archived_recipient_history_and_pending_recovery_survive_restart() -> TestResult {
        use crate::rollover::{RecoveryBundle, tests::signed_abort};
        let (enrollment, signer) = fixture()?;
        let parent = tempfile::tempdir()?;
        let mut chain = Vec::new();
        let path = parent.path().join("history");
        let recipient = RoutePinStore::provision(&path, enrollment.clone())?;
        let genesis = recipient.current()?;
        let mut prior = genesis.clone();
        for generation in 2u8..=36 {
            let mut address = vec![generation; 32];
            let material = [b".onion checksum".as_slice(), address.as_slice(), &[3]].concat();
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA3_256, &material);
            address.extend_from_slice(&hash.as_ref()[..2]);
            address.push(3);
            let host = data_encoding::BASE32_NOPAD
                .encode(&address)
                .to_ascii_lowercase();
            let offer = signed_offer(
                &enrollment,
                &prior,
                u64::from(generation),
                &format!("{host}.onion:443"),
                &signer,
            )?;
            let decision = if generation == 36 {
                signed_commit(&offer, &signer)?
            } else {
                signed_abort(&offer, &signer)?
            };
            prior.lineage = decision.decision.commitment()?;
            chain.push((offer, decision));
        }
        let bundle = RecoveryBundle::from_json(&RecoveryBundle::to_json(&chain)?)?;
        let rows = bundle.transitions();
        let history = recipient.replay_aborted(genesis.revision(), &rows[..34])?;
        let floor = history.checkpoint();
        drop(recipient);
        let restarted = RoutePinStore::open(&path, enrollment.clone(), floor)?;
        let current = restarted.current()?;
        assert_eq!(current.high_water().get(), 35);
        assert_eq!(current.active(), genesis.active());
        assert!(restarted.recovery_suffix(current.revision(), rows)? == &rows[34..]);
        let hot: Document = serde_json::from_slice(&std::fs::read(path.join(STATE))?)?;
        assert!(!hot.archive.is_empty() && hot.history.len() < 16);

        // The entire chain can also arrive at an offline genesis recipient.
        // Persisting this plan alone must never switch its route.
        let path = parent.path().join("recovering");
        let offline = RoutePinStore::provision(&path, enrollment.clone())?;
        let plan = offline.stage_recovery(offline.current()?.revision(), rows, || {})?;
        let floor = plan.checkpoint();
        drop(offline);
        let recovered = RoutePinStore::open(&path, enrollment.clone(), floor)?;
        let pending = recovered.current()?;
        assert!(pending.is_recovering() && pending.committed.is_none());
        assert_eq!(pending.active(), genesis.active());
        assert_eq!(pending.high_water().get(), 36);
        assert!(recovered.recovery_transition(pending.revision())? == rows[34]);
        let hot: Document = serde_json::from_slice(&std::fs::read(path.join(STATE))?)?;
        assert!(!hot.recovery_archive.is_empty());
        drop(recovered);
        let page = std::fs::read_dir(&path)?
            .filter_map(std::result::Result::ok)
            .find(|file| {
                file.file_name()
                    .to_string_lossy()
                    .starts_with("signed-history-v1-")
            })
            .ok_or("missing signed page")?;
        std::fs::rename(page.path(), path.join("withheld"))?;
        assert!(RoutePinStore::open(&path, enrollment, floor).is_err());
        Ok(())
    }

    #[test]
    fn hub_history_keeps_genesis_open_until_the_first_signed_commit() -> TestResult {
        use crate::rollover::{RecoveryBundle, tests::signed_abort};
        let (enrollment, signer) = fixture()?;
        let parent = tempfile::tempdir()?;
        let store = RoutePinStore::provision(&parent.path().join("pins"), enrollment.clone())?;
        let mut prior = store.current()?;
        let record = prior.active_record();
        let genesis_open = |history: &VerifiedHubClientHistory| {
            history.first_commit().is_none()
                && history
                    .uncommitted_genesis()
                    .is_some_and(|(found, route)| found == record && route.generation == 1)
        };
        assert!(genesis_open(&enrollment.verify_hub_observer_history(None)?));

        let offer = signed_offer(&enrollment, &prior, 2, INTERMEDIATE, &signer)?;
        let abort = signed_abort(&offer, &signer)?;
        prior.lineage = abort.decision.commitment()?;
        let mut chain = vec![(offer, abort)];
        let bundle = RecoveryBundle::from_json(&RecoveryBundle::to_json(&chain)?)?;
        assert!(genesis_open(
            &enrollment.verify_hub_observer_history(Some(&bundle))?
        ));

        let offer = signed_offer(&enrollment, &prior, 3, TERMINAL, &signer)?;
        let commit = signed_commit(&offer, &signer)?;
        let successor = commit.decision.commitment()?;
        chain.push((offer, commit));
        let bundle = RecoveryBundle::from_json(&RecoveryBundle::to_json(&chain)?)?;
        let history = enrollment.verify_hub_observer_history(Some(&bundle))?;
        assert!(history.uncommitted_genesis().is_none());
        assert_eq!(history.first_commit(), Some(successor));
        Ok(())
    }

    #[cfg(feature = "terminal")]
    #[test]
    fn terminal_open_origins_include_only_installed_commits_and_genesis() -> TestResult {
        let (enrollment, signer) = fixture()?;
        let parent = tempfile::tempdir()?;
        let path = parent.path().join("pins");
        let store = RoutePinStore::provision(&path, enrollment.clone())?;
        let genesis = store.current()?;
        let first = signed_offer(&enrollment, &genesis, 2, INTERMEDIATE, &signer)?;
        let commit = signed_commit(&first, &signer)?;
        let successor = commit.decision.commitment()?;
        let staged = store.stage_at(genesis.revision(), first.clone(), 150)?;
        assert_eq!(staged.committed_records, vec![genesis.active_record()]);
        let recovering =
            store.stage_recovery(staged.revision(), &[(first.clone(), commit.clone())], || {})?;
        assert_eq!(recovering.committed_records, vec![genesis.active_record()]);

        let committed_path = parent.path().join("installed");
        let committed_store = RoutePinStore::provision(&committed_path, enrollment.clone())?;
        let staged = committed_store.stage_at(committed_store.current()?.revision(), first, 150)?;
        let committed = committed_store.finish(staged.revision(), commit, 150, |_| Ok(()))?;
        assert_eq!(committed.active_record(), successor);

        let next = signed_offer(&enrollment, &committed, 3, TERMINAL, &signer)?;
        let abort = crate::rollover::tests::signed_abort(&next, &signer)?;
        let staged = committed_store.stage_at(committed.revision(), next, 150)?;
        let aborted = committed_store.abort_at(staged.revision(), abort, 301)?;
        let reopened = RoutePinStore::open(&committed_path, enrollment, aborted.checkpoint())?;
        let reopened = reopened.current()?;
        assert_eq!(
            reopened.committed_records,
            vec![genesis.active_record(), successor]
        );
        assert!(!reopened.committed_records.contains(&reopened.lineage()));
        Ok(())
    }

    #[test]
    fn rejected_commit_checkpoint_leaves_pending_journal_unchanged() -> TestResult {
        let (enrollment, signer) = fixture()?;
        let parent = tempfile::tempdir()?;
        let path = parent.path().join("pins");
        let store = RoutePinStore::provision(&path, enrollment.clone())?;
        let genesis = store.current()?;
        let offer = signed_offer(&enrollment, &genesis, 2, INTERMEDIATE, &signer)?;
        let staged = store.stage_at(genesis.revision(), offer.clone(), 150)?;
        let before = std::fs::read(path.join(STATE))?;
        let result = store.finish(
            staged.revision(),
            signed_commit(&offer, &signer)?,
            150,
            |previous| {
                assert!(previous.checkpoint() == staged.checkpoint());
                Err(RolloverError::Checkpoint)
            },
        );
        assert!(matches!(result, Err(RolloverError::Checkpoint)));
        assert_eq!(std::fs::read(path.join(STATE))?, before);
        assert!(store.read_marker()?.is_none());
        Ok(())
    }

    #[test]
    fn recovering_two_commits_fences_intermediates_and_retains_the_plan_floor() -> TestResult {
        let (enrollment, signer) = fixture()?;
        exercise_two_commit_recovery(enrollment, &signer)
    }

    fn exercise_two_commit_recovery(
        enrollment: RolloverEnrollment,
        signer: &aws_lc_rs::signature::PqdsaKeyPair,
    ) -> TestResult {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("recovering");
        let older_path = fixture.path().join("older");
        let shorter_path = fixture.path().join("shorter-plan");
        let store = RoutePinStore::provision(&path, enrollment.clone())?;
        let older = RoutePinStore::provision(&older_path, enrollment.clone())?;
        let shorter = RoutePinStore::provision(&shorter_path, enrollment.clone())?;
        let genesis = store.current()?;
        let first = signed_offer(&enrollment, &genesis, 2, INTERMEDIATE, signer)?;
        let first_commit = signed_commit(&first, signer)?;
        let older_state = older.edit(
            older.current()?.revision(),
            |document, _| {
                document.history.push(Completed {
                    offer: first.clone(),
                    decision: first_commit.clone(),
                });
                Ok(())
            },
            |_| Ok(()),
        )?;
        let terminal = signed_offer(&enrollment, &older_state, 3, TERMINAL, signer)?;
        let terminal_commit = signed_commit(&terminal, signer)?;
        let chain = [(first, first_commit), (terminal.clone(), terminal_commit)];
        assert_eq!(store.recovery_suffix(genesis.revision(), &chain)?.len(), 2);

        let first = store.stage_recovery(genesis.revision(), &chain[..1], || {})?;
        let first_floor = first.checkpoint();
        shorter.stage_recovery(shorter.current()?.revision(), &chain[..1], || {})?;
        let first_bytes = std::fs::read(path.join(STATE))?;
        let fork = signed_offer(&enrollment, &genesis, 2, TERMINAL, signer)?;
        let fork_commit = signed_commit(&fork, signer)?;
        let fork = [(fork, fork_commit)];
        assert!(matches!(
            store.recovery_suffix(first.revision(), &fork),
            Err(RolloverError::Conflict)
        ));
        assert!(matches!(
            store.stage_recovery(first.revision(), &fork, || {}),
            Err(RolloverError::Conflict)
        ));
        assert!(store.current()?.revision() == first.revision());

        let extension = store.recovery_suffix(first.revision(), &chain)?;
        assert_eq!(extension.len(), 2);
        let staged = store.stage_recovery(first.revision(), extension, || {})?;
        assert!(staged.is_recovering());
        assert_eq!(staged.active(), genesis.active());
        assert_eq!(staged.high_water().get(), 3);
        let terminal_transition = store.recovery_transition(staged.revision())?;
        assert!(terminal_transition == chain[1]);
        let floor = staged.checkpoint();
        assert!(floor != first_floor);
        assert!(
            store
                .recovery_suffix(staged.revision(), &chain[..1])?
                .is_empty()
        );
        assert!(matches!(
            store.stage_recovery(staged.revision(), &chain[..1], || {}),
            Err(RolloverError::Conflict)
        ));
        assert!(matches!(
            RoutePinStore::open(&shorter_path, enrollment.clone(), floor),
            Err(RolloverError::Stale)
        ));
        assert!(matches!(
            RoutePinStore::open(&older_path, enrollment.clone(), floor),
            Err(RolloverError::Stale)
        ));

        // The extended state is durable but the independent owner still retains
        // the first plan. Recover the exact after-image from the marked write.
        let after = std::fs::read(path.join(STATE))?;
        let marker = WriteAhead {
            root: enrollment.root_digest,
            before: digest(&first_bytes),
            after: digest(&after),
        };
        store.write(WRITE_AHEAD, &encode(&marker)?)?;
        let interrupted = RoutePinStore::open(&path, enrollment.clone(), first_floor)?;
        assert!(matches!(
            interrupted.current(),
            Err(RolloverError::OutcomeUncertain)
        ));
        let recovered = interrupted.reconcile()?;
        assert!(recovered.checkpoint() == floor);
        assert!(interrupted.recovery_transition(recovered.revision())?.0 == terminal);

        let restarted = RoutePinStore::open(&path, enrollment.clone(), floor)?;
        let pending = restarted.current()?;
        assert!(pending.is_recovering());
        assert_eq!(pending.active(), genesis.active());
        assert!(restarted.recovery_transition(pending.revision())?.0 == terminal);
        assert!(matches!(
            restarted.stage_at(pending.revision(), terminal.clone(), 150),
            Err(RolloverError::RecoveryPending)
        ));

        // Model the completed WAL image before the independent owner records
        // the new active checkpoint. The actual path also requires live proof.
        let installed = restarted.edit_recovery(
            pending.revision(),
            true,
            |document, _| install_recovery(document),
            |_| Ok(()),
        )?;
        assert!(!installed.is_recovering());
        let old_owner = RoutePinStore::open(&path, enrollment.clone(), first_floor)?.current()?;
        assert_eq!(old_owner.active().generation().get(), 3);
        let reopened = RoutePinStore::open(&path, enrollment, floor)?.current()?;
        assert_eq!(reopened.active().generation().get(), 3);
        assert_eq!(reopened.active().locator().to_string(), TERMINAL);
        assert!(reopened.checkpoint() != floor);
        Ok(())
    }
}
