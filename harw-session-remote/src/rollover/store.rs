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
use serde::{Deserialize, Serialize};

use super::*;

const STATE: &str = "routes-v1.json";
const WRITE_AHEAD: &str = "transition-v1.pending";
const LOCK: &str = "writer.lock";
const CARRIER: &str = "carrier.lock";
const HISTORY_LIMIT: usize = 32;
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
    history: Vec<Completed>,
    pending: Option<SignedOffer>,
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
        if !root.is_absolute() || enrollment.minimum_observed != LocatorGeneration::FIRST {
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
                history: Vec::new(),
                pending: None,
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

    #[cfg(feature = "onion")]
    pub(crate) fn commit(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        proof: crate::connector::rollover::CandidateProof,
        fence: impl FnOnce() -> Result<()>,
    ) -> Result<PinSnapshot> {
        if !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
            return Err(RolloverError::Invalid);
        }
        let offer = decision.decision.offer_digest;
        self.finish(expected, decision, now_ms()?, |previous| {
            let pending = previous.pending.as_ref().ok_or(RolloverError::Stale)?;
            if !pending.offer.is_live(now_ms()?) {
                return Err(RolloverError::Expired);
            }
            proof.require_live(self.enrollment.root_digest, expected, offer)?;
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
        if view.revision != expected {
            return Err(RolloverError::Stale);
        }
        let offer = view.pending.ok_or(RolloverError::Stale)?;
        self.enrollment.verify_decision(&offer, decision)?;
        check_decision_time(&offer, decision, now_ms()?)?;
        Ok(offer)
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
                self.enrollment.verify_decision(&offer, &decision)?;
                check_decision_time(&offer, &decision, now_ms)?;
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
        let _guard = self.lock()?;
        self.require_clean()?;
        let (mut document, before, previous) = self.load()?;
        if expected != previous.revision {
            return Err(RolloverError::Stale);
        }
        change(&mut document, &previous)?;
        let after = encode(&document)?;
        let snapshot = self.verify(&document, &after)?;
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
        let document: Document =
            serde_json::from_slice(&contents).map_err(|_| RolloverError::Invalid)?;
        if encode(&document)? != contents {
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
        #[cfg(feature = "onion")]
        let mut committed = None;
        for row in &doc.history {
            replay.reserve(enrollment, &row.offer)?;
            retains |= retained.is_some_and(|value| value == replay.checkpoint());
            replay.decide(enrollment, &row.offer, &row.decision)?;
            #[cfg(feature = "onion")]
            if matches!(row.decision.decision.kind, DecisionKind::Commit { .. }) {
                committed = Some(
                    harw_protocol::onion_rollover::CommittedAck::from_transition(
                        &row.offer.offer,
                        &row.decision.decision,
                        enrollment.root_digest,
                    )?,
                );
            }
            retains |= retained.is_some_and(|value| value == replay.checkpoint());
        }
        if let Some(pending) = &doc.pending {
            replay.reserve(enrollment, pending)?;
        }
        retains |= retained.is_some_and(|value| value == replay.checkpoint());
        if !retains || replay.high_water < enrollment.minimum_observed {
            return Err(RolloverError::Stale);
        }
        let checkpoint = replay.checkpoint();
        Ok(PinSnapshot {
            revision: PinRevision(digest(contents)),
            active: replay.active,
            active_record: replay.record,
            lineage: replay.lineage,
            high_water: replay.high_water,
            pending: doc.pending.clone(),
            #[cfg(feature = "onion")]
            committed,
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

fn check_decision_time(offer: &SignedOffer, decision: &SignedDecision, now_ms: u64) -> Result<()> {
    if decision.decision.decided_at_ms > now_ms
        || (matches!(decision.decision.kind, DecisionKind::Commit { .. })
            && !offer.offer.is_live(now_ms))
    {
        return Err(RolloverError::Expired);
    }
    Ok(())
}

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
            high_water: active.generation(),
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
