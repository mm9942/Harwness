//! Durable reservations for a single admitted sealed-control context.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::{fd::AsFd, unix::fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, read_dir_names,
    same_file_at, unlink_at, write_atomic_at_with_outcome,
};
use harw_protocol::e2ee::{
    MAX_SEALED_CONTROL_FRAME_BYTES, SealedControlFrame, SealedControlHeader, SealedControlPlane,
    receipt::ChildInfoReceipt,
};
use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

mod custody;
mod diagnostics;
mod history;
mod migration;
mod retained;

pub(super) use custody::Role as JournalRole;
pub use diagnostics::SealedQueueStatus;
pub use history::{EndpointApproval, EndpointApprovalPin, EndpointApprovalReview};
pub use migration::{ChildInfoJournal, ChildInfoJournalReview};

const STATE: &str = "reservations-v1.json";
const FLOOR: &str = "floor-v1.json";
const INITIALIZING: &str = "sealed-delivery-initializing-v1.json";
pub(super) const LOCK: &str = "receiver.lock";
const MAX_ACTIVE: usize = 128;
const MAX_BYTES: u64 = 64 * 1024;
const MAX_FLOOR_BYTES: u64 = 512;
const CHILD_INFO_REFERENCES: &str = "child-info-references-v1.json";
const CHILD_INFO_STAGED: &str = "child-info-staged-v1.bin";
const MAX_CHILD_INFO_REFERENCES_BYTES: u64 = 96 * 1024;
const VERSION: u8 = 1;
const REPLAY_BATCH: usize = 2;
const CHILD_INFO_RECOVERY_FLOOR: &str = "child-info-recovery-floor-v1.json";
const MAX_RECOVERY_FLOOR_BYTES: u64 = 96 * 1024;

/// Keep the latest checkpoint in the domain's independently protected
/// receipt store. Restoring this journal must preserve that floor.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedDeliveryCheckpoint {
    scope: ContentDigest,
    next_sequence: u64,
    state: ContentDigest,
}

impl SealedDeliveryCheckpoint {
    /// True if this checkpoint can replace the prior retained floor of the
    /// same context. Use inside the domain's atomic retention transaction.
    #[must_use]
    pub fn covers(self, prior: Self) -> bool {
        self.scope == prior.scope && (self.next_sequence > prior.next_sequence || self == prior)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SealedDeliveryError {
    #[error("sealed delivery storage unavailable")]
    Storage,
    #[error("sealed delivery reservation may have committed")]
    Uncertain,
    #[error("sealed delivery scope or time is invalid")]
    NotAdmitted,
    #[error("sealed delivery already reserved")]
    Duplicate,
    #[error("sealed delivery identity conflict")]
    Conflict,
    #[error("sealed delivery sequence is not current")]
    Sequence,
    #[error("sealed delivery capacity exceeded")]
    Capacity,
}

use SealedDeliveryError as Error;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    sequence: u64,
    message_id: [u8; 16],
    frame: ContentDigest,
    expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    agent_internal: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    staged_child_info: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Expected recipient transcript row for one durably reserved frame.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildInfoTranscriptReference {
    frame: ContentDigest,
    sequence: u64,
    message_id: [u8; 16],
    retire_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<u8>,
    pub item: ItemId,
    pub result_digest: ContentDigest,
}

impl ChildInfoTranscriptReference {
    pub(super) fn matches_receipt(
        &self,
        receipt: &harw_protocol::e2ee::receipt::ChildInfoReceipt,
    ) -> bool {
        self.frame.as_bytes() == &receipt.ciphertext
            && self.sequence == receipt.sequence
            && self.message_id == receipt.message_id
            && receipt.completed_at_ms < self.retire_at_ms
    }
}

/// A bounded encrypted recovery item with the recipient's durable correlation.
pub struct PendingChildInfo {
    pub reference: ChildInfoTranscriptReference,
    pub ciphertext: Vec<u8>,
}

impl PendingChildInfo {
    pub fn sequence(&self) -> u64 {
        self.reference.sequence
    }
}

fn child_info_slot(slot: u8) -> String {
    format!("child-info-frame-{slot:03}.bin")
}

/// Durable evidence that an authenticated reservation stopped before inbox admission.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildInfoRejection {
    frame: ContentDigest,
    sequence: u64,
    message_id: [u8; 16],
    retire_at_ms: u64,
    pub(super) observed_at_ms: u64,
}

impl ChildInfoRejection {
    pub(super) fn matches_receipt(&self, receipt: &ChildInfoReceipt, now_ms: u64) -> bool {
        self.frame.as_bytes() == &receipt.ciphertext
            && self.sequence == receipt.sequence
            && self.message_id == receipt.message_id
            && self.observed_at_ms == receipt.completed_at_ms
            && (self.observed_at_ms..self.retire_at_ms).contains(&now_ms)
    }
}

/// One of the mutually exclusive recovery records for an exact frame.
pub enum ChildInfoEvidence {
    Transcript(ChildInfoTranscriptReference),
    Rejected(ChildInfoRejection),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildInfoRecoveryFloor {
    scope: ContentDigest,
    observed_at_ms: u64,
    consumed: Vec<RetainedChildInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    correlations: Vec<RetainedChildInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rejections: Vec<ChildInfoRejection>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedChildInfo {
    sequence: u64,
    frame: ContentDigest,
    retain_until_ms: u64,
}

impl ChildInfoRecoveryFloor {
    fn blocks(&self, reference: &ChildInfoTranscriptReference) -> bool {
        self.consumed
            .iter()
            .any(|entry| entry.sequence == reference.sequence)
            || self
                .rejections
                .iter()
                .any(|entry| entry.sequence == reference.sequence)
    }

    fn check(&self, state: &State, now_ms: u64) -> Result<(), Error> {
        let mut sequences = BTreeSet::new();
        if self.scope != state.scope
            || self.consumed.len() > MAX_ACTIVE
            || self.correlations.len() > MAX_ACTIVE
            || self.rejections.len() > MAX_ACTIVE
            || self.consumed.iter().chain(&self.correlations).any(|entry| {
                entry.sequence >= state.next_sequence
                    || entry.frame.as_bytes() == &[0; 32]
                    || entry.retain_until_ms <= self.observed_at_ms
                    || !sequences.insert(entry.sequence)
            })
            || self.rejections.iter().any(|entry| {
                entry.sequence >= state.next_sequence
                    || entry.frame.as_bytes() == &[0; 32]
                    || entry.message_id == [0; 16]
                    || entry.observed_at_ms == 0
                    || entry.observed_at_ms > self.observed_at_ms
                    || entry.retire_at_ms <= self.observed_at_ms
                    || !sequences.insert(entry.sequence)
            })
        {
            return Err(Error::Conflict);
        }
        if now_ms < self.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        Ok(())
    }

    fn observe(&mut self, now_ms: u64) {
        self.observed_at_ms = now_ms;
        self.consumed.retain(|entry| now_ms < entry.retain_until_ms);
        self.correlations
            .retain(|entry| now_ms < entry.retain_until_ms);
        self.rejections.retain(|entry| now_ms < entry.retire_at_ms);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildInfoReferences {
    scope: ContentDigest,
    proofs: Vec<ChildInfoTranscriptReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rejections: Vec<ChildInfoRejection>,
}

impl ChildInfoReferences {
    fn check(&self, scope: ContentDigest) -> Result<(), Error> {
        let mut frames = BTreeSet::new();
        let mut sequences = BTreeSet::new();
        let mut slots = BTreeSet::new();
        if self.scope != scope
            || self.proofs.len().saturating_add(self.rejections.len()) > MAX_ACTIVE
            || self.proofs.iter().any(|entry| {
                entry.frame.as_bytes() == &[0; 32]
                    || entry.result_digest.as_bytes() == &[0; 32]
                    || entry.message_id == [0; 16]
                    || entry.retire_at_ms == 0
                    || entry.item.as_str().len() > 128
                    || entry
                        .slot
                        .is_some_and(|slot| usize::from(slot) >= MAX_ACTIVE || !slots.insert(slot))
                    || !frames.insert(*entry.frame.as_bytes())
                    || !sequences.insert(entry.sequence)
            })
            || self.rejections.iter().any(|entry| {
                entry.frame.as_bytes() == &[0; 32]
                    || entry.message_id == [0; 16]
                    || entry.observed_at_ms == 0
                    || entry.observed_at_ms >= entry.retire_at_ms
                    || !frames.insert(*entry.frame.as_bytes())
                    || !sequences.insert(entry.sequence)
            })
        {
            return Err(Error::Storage);
        }
        Ok(())
    }

    fn add_rejection(&mut self, rejection: ChildInfoRejection) -> Result<bool, Error> {
        if self
            .proofs
            .iter()
            .any(|entry| entry.sequence == rejection.sequence)
        {
            return Err(Error::Conflict);
        }
        if let Some(existing) = self
            .rejections
            .iter()
            .find(|row| row.sequence == rejection.sequence)
        {
            return if existing == &rejection {
                Ok(false)
            } else {
                Err(Error::Conflict)
            };
        }
        if self.proofs.len() + self.rejections.len() >= MAX_ACTIVE {
            return Err(Error::Capacity);
        }
        self.rejections.push(rejection);
        Ok(true)
    }

    fn prune(&mut self, now_ms: u64) {
        self.proofs.retain(|entry| now_ms < entry.retire_at_ms);
        self.rejections.retain(|entry| now_ms < entry.retire_at_ms);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    scope: ContentDigest,
    next_sequence: u64,
    previous: Option<SealedDeliveryCheckpoint>,
    observed_at_ms: u64,
    live: Vec<Entry>,
}

impl State {
    fn check(&self, scope: ContentDigest) -> Result<(), Error> {
        let mut ids = BTreeSet::new();
        let valid_predecessor = match self.previous {
            None => self.next_sequence == 0,
            Some(prior) => {
                prior.scope == scope
                    && prior.next_sequence.checked_add(1) == Some(self.next_sequence)
            }
        };
        if self.version != VERSION
            || self.scope != scope
            || !valid_predecessor
            || self.live.len() > MAX_ACTIVE
            || self
                .live
                .windows(2)
                .any(|pair| pair[0].sequence >= pair[1].sequence)
            || self.live.iter().any(|entry| {
                entry.sequence >= self.next_sequence
                    || entry.expires_at_ms <= self.observed_at_ms
                    || entry.message_id == [0; 16]
                    || entry.frame.as_bytes() == &[0; 32]
                    || entry.staged_child_info && !entry.agent_internal
                    || !ids.insert(entry.message_id)
            })
        {
            return Err(Error::Storage);
        }
        Ok(())
    }

    fn checkpoint(&self, bytes: &[u8]) -> SealedDeliveryCheckpoint {
        SealedDeliveryCheckpoint {
            scope: self.scope,
            next_sequence: self.next_sequence,
            state: ContentDigest::of(bytes),
        }
    }
}

/// One private, pre-provisioned journal per exact context commitment.
/// A durable reservation precedes any plaintext exposure.
pub struct SealedDeliveryStore {
    files: PrivateDirectory,
    scope: ContentDigest,
    observed: Mutex<SealedDeliveryCheckpoint>,
}

impl SealedDeliveryStore {
    /// Create a freshly admitted context. Existing directories are never
    /// reinitialized. A new context starts at sequence zero.
    pub fn provision(root: &Path, scope: ContentDigest) -> Result<Self, Error> {
        if scope.as_bytes() == &[0; 32] {
            return Err(Error::NotAdmitted);
        }
        let (files, parent) = PrivateDirectory::create(root)?;
        let _guard = files.lock()?;
        let files = files.protected(JournalRole::Recipient, scope, true)?;
        let state = State {
            version: VERSION,
            scope,
            next_sequence: 0,
            previous: None,
            observed_at_ms: 0,
            live: Vec::new(),
        };
        let checkpoint = write_state(&files, &state)?;
        parent.sync_all().map_err(|_| Error::Uncertain)?;
        Ok(Self::new(files, checkpoint))
    }

    /// Reopen existing state with an independently retained floor. Missing,
    /// older and equal-but-different states are refused.
    pub fn reopen(root: &Path, minimum: SealedDeliveryCheckpoint) -> Result<Self, Error> {
        let store = Self::new(
            PrivateDirectory::open(root)?.protected(
                JournalRole::Recipient,
                minimum.scope,
                false,
            )?,
            minimum,
        );
        store.checkpoint()?;
        Ok(store)
    }

    fn new(files: PrivateDirectory, checkpoint: SealedDeliveryCheckpoint) -> Self {
        Self {
            files,
            scope: checkpoint.scope,
            observed: Mutex::new(checkpoint),
        }
    }

    pub fn checkpoint(&self) -> Result<SealedDeliveryCheckpoint, Error> {
        Ok(self.snapshot()?.1)
    }

    fn snapshot(&self) -> Result<(State, SealedDeliveryCheckpoint), Error> {
        let _guard = self.files.lock()?;
        let (state, checkpoint) = self.load()?;
        self.remember(checkpoint)?;
        self.files.dir.sync_all().map_err(|_| Error::Uncertain)?;
        Ok((state, checkpoint))
    }

    pub(super) fn reserve(
        &self,
        header: &SealedControlHeader,
        frame: ContentDigest,
        now_ms: u64,
        expected_floor: SealedDeliveryCheckpoint,
        staged: Option<&[u8]>,
        retain: impl FnOnce(SealedDeliveryCheckpoint) -> Result<(), Error>,
    ) -> Result<SealedDeliveryCheckpoint, Error> {
        if &header.context_commitment != self.scope.as_bytes()
            || now_ms < header.issued_at_ms
            || now_ms >= header.expires_at_ms
        {
            return Err(Error::NotAdmitted);
        }
        let _guard = self.files.lock()?;
        let (mut state, previous) = self.load()?;
        self.remember(previous)?;
        if previous != expected_floor {
            return Err(Error::Uncertain);
        }
        if now_ms < state.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        state.live.retain(|entry| now_ms < entry.expires_at_ms);
        if let Some(entry) = state.live.iter().find(|entry| {
            entry.sequence == header.sequence || entry.message_id == header.message_id
        }) {
            return Err(
                if entry.frame == frame
                    && entry.sequence == header.sequence
                    && entry.message_id == header.message_id
                {
                    Error::Duplicate
                } else {
                    Error::Conflict
                },
            );
        }
        if header.sequence != state.next_sequence {
            return Err(Error::Sequence);
        }
        if state.live.len() == MAX_ACTIVE {
            return Err(Error::Capacity);
        }
        state.next_sequence = state.next_sequence.checked_add(1).ok_or(Error::Capacity)?;
        state.previous = Some(previous);
        state.observed_at_ms = now_ms;
        state.live.push(Entry {
            sequence: header.sequence,
            message_id: header.message_id,
            frame,
            expires_at_ms: header.expires_at_ms,
            agent_internal: header.plane == SealedControlPlane::AgentInternal,
            staged_child_info: staged.is_some(),
        });
        state.check(self.scope)?;
        if let Some(wire) = staged {
            self.files.write(
                CHILD_INFO_STAGED,
                wire,
                MAX_SEALED_CONTROL_FRAME_BYTES as u64,
            )?;
        }
        let checkpoint = write_state(&self.files, &state)?;
        self.remember(checkpoint)?;
        retain(checkpoint).map_err(|_| Error::Uncertain)?;
        Ok(checkpoint)
    }

    fn remember(&self, checkpoint: SealedDeliveryCheckpoint) -> Result<(), Error> {
        let mut minimum = self.observed.lock().map_err(|_| Error::Storage)?;
        if !checkpoint.covers(*minimum) {
            return Err(Error::Conflict);
        }
        *minimum = checkpoint;
        Ok(())
    }

    fn load(&self) -> Result<(State, SealedDeliveryCheckpoint), Error> {
        let bytes = self.files.read(STATE, MAX_BYTES)?;
        let state: State = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
        state.check(self.scope)?;
        let checkpoint = state.checkpoint(&bytes);
        Ok((state, checkpoint))
    }
}

enum InterruptedReservation {
    Refuse,
    Retire,
    RejectChildInfo {
        now_ms: u64,
        endpoint_deadline_ms: u64,
        receipt_grace_ms: u64,
    },
}

/// Mounted journal and floor in separately managed private directories.
/// The floor directory must be excluded from journal backups and restores.
pub struct SealedDeliveryLedger {
    journal: SealedDeliveryStore,
    floor: PrivateDirectory,
}

impl SealedDeliveryLedger {
    /// Create a freshly admitted context and its independent floor.
    pub fn provision(journal: &Path, floor: &Path, scope: ContentDigest) -> Result<Self, Error> {
        let (journal_path, floor_path) = separate_paths(journal, floor)?;
        let journal = SealedDeliveryStore::provision(&journal_path, scope)?;
        let (floor, parent) = PrivateDirectory::create(&floor_path)?;
        let _guard = floor.lock()?;
        let floor = floor.protected(JournalRole::Receipts, scope, true)?;
        write_floor(&floor, journal.checkpoint()?)?;
        parent.sync_all().map_err(|_| Error::Uncertain)?;
        Ok(Self { journal, floor })
    }

    /// Finish first-use provisioning under the unpublished recipient grant.
    pub fn initialize_unpublished(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
    ) -> Result<Self, Error> {
        if scope.as_bytes() == &[0; 32] {
            return Err(Error::NotAdmitted);
        }
        let (journal_path, floor_path) = separate_paths(journal, floor)?;
        let state = State {
            version: VERSION,
            scope,
            next_sequence: 0,
            previous: None,
            observed_at_ms: 0,
            live: Vec::new(),
        };
        let wire = serde_json::to_vec(&state).map_err(|_| Error::Storage)?;
        let checkpoint = state.checkpoint(&wire);
        let retained = serde_json::to_vec(&checkpoint).map_err(|_| Error::Storage)?;
        let (journal, floor) = initialize_unpublished_pair(
            &journal_path,
            &floor_path,
            scope,
            JournalRole::Recipient,
            INITIALIZING,
            GenesisRecord {
                name: STATE,
                bytes: &wire,
                limit: MAX_BYTES,
            },
            GenesisRecord {
                name: FLOOR,
                bytes: &retained,
                limit: MAX_FLOOR_BYTES,
            },
        )?;
        Ok(Self {
            journal: SealedDeliveryStore::new(journal, checkpoint),
            floor,
        })
    }

    /// Mount current state. An interrupted update requires reconciliation.
    pub fn reopen(journal: &Path, floor: &Path, scope: ContentDigest) -> Result<Self, Error> {
        Self::mount(journal, floor, scope, InterruptedReservation::Refuse)
    }

    /// Retire the one reservation durably appended before an interrupted
    /// floor update. No payload is released and no reservation is retried.
    pub fn reconcile_interrupted(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
    ) -> Result<Self, Error> {
        Self::mount(journal, floor, scope, InterruptedReservation::Retire)
    }

    /// Reconcile the recipient's dedicated child-information journal. When
    /// the independent floor is one complete reservation behind, no opener
    /// could have admitted that reservation. Commit the exact rejection
    /// before moving the floor so another crash does not lose that evidence.
    pub fn reconcile_child_info_interrupted(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
        now_ms: u64,
        endpoint_deadline_ms: u64,
        receipt_grace_ms: u64,
    ) -> Result<Self, Error> {
        Self::mount(
            journal,
            floor,
            scope,
            InterruptedReservation::RejectChildInfo {
                now_ms,
                endpoint_deadline_ms,
                receipt_grace_ms,
            },
        )
    }

    fn mount(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
        recovery: InterruptedReservation,
    ) -> Result<Self, Error> {
        let (journal_path, floor_path) = separate_paths(journal, floor)?;
        let floor = PrivateDirectory::open(&floor_path)?;
        let _guard = floor.lock()?;
        let floor = floor.protected(JournalRole::Receipts, scope, false)?;
        let retained = read_floor(&floor, scope, None)?;
        let journal = SealedDeliveryStore::reopen(&journal_path, retained)?;
        journal.files.require_distinct(&floor)?;
        let ledger = Self { journal, floor };
        let child_info_time = match &recovery {
            InterruptedReservation::RejectChildInfo { now_ms, .. } => Some(*now_ms),
            _ => None,
        };
        ledger.reconcile_head(retained, recovery)?;
        if let Some(now_ms) = child_info_time {
            ledger.remove_unreferenced_child_info_slots(now_ms)?;
        }
        Ok(ledger)
    }

    /// Called under the independent floor lock after mounting a child queue.
    fn remove_unreferenced_child_info_slots(&self, now_ms: u64) -> Result<(), Error> {
        let state = self.current_reservations()?;
        if now_ms < state.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        self.recovery_floor(&state, now_ms)?;
        let references = self.child_info_references()?;
        let used: BTreeSet<_> = references
            .proofs
            .iter()
            .filter_map(|row| row.slot)
            .collect();
        // A crash can leave a ciphertext file just before its reference is
        // installed. Remove only reserved slot names with no durable reference.
        for slot in (0..MAX_ACTIVE).filter_map(|index| u8::try_from(index).ok()) {
            if !used.contains(&slot) {
                self.journal.files.remove(&child_info_slot(slot))?;
            }
        }
        Ok(())
    }

    /// Repair a single interrupted reservation in an already mounted
    /// child-information grant. All callers share the independent floor lock.
    pub fn reconcile_child_info_head(
        &self,
        now_ms: u64,
        endpoint_deadline_ms: u64,
        receipt_grace_ms: u64,
    ) -> Result<(), Error> {
        let _floor = self.floor.lock()?;
        let retained = read_floor(&self.floor, self.journal.scope, None)?;
        self.reconcile_head(
            retained,
            InterruptedReservation::RejectChildInfo {
                now_ms,
                endpoint_deadline_ms,
                receipt_grace_ms,
            },
        )
    }

    fn reconcile_head(
        &self,
        retained: SealedDeliveryCheckpoint,
        recovery: InterruptedReservation,
    ) -> Result<(), Error> {
        let (state, current) = self.journal.snapshot()?;
        if current == retained {
            return Ok(());
        }
        if state.previous != Some(retained) || matches!(recovery, InterruptedReservation::Refuse) {
            return Err(Error::Uncertain);
        }
        if let InterruptedReservation::RejectChildInfo {
            now_ms,
            endpoint_deadline_ms,
            receipt_grace_ms,
        } = recovery
        {
            self.reject_interrupted_child_info(
                &state,
                retained,
                now_ms,
                endpoint_deadline_ms,
                receipt_grace_ms,
            )?;
        }
        retained::advance(&self.floor, retained, current)
    }

    fn reject_interrupted_child_info(
        &self,
        state: &State,
        retained: SealedDeliveryCheckpoint,
        now_ms: u64,
        endpoint_deadline_ms: u64,
        receipt_grace_ms: u64,
    ) -> Result<(), Error> {
        if now_ms < state.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        let entry = state
            .live
            .last()
            .filter(|entry| entry.sequence == retained.next_sequence)
            .ok_or(Error::Conflict)?;
        let retire_at_ms = entry
            .expires_at_ms
            .saturating_add(receipt_grace_ms)
            .min(endpoint_deadline_ms);
        if !entry.agent_internal || now_ms >= retire_at_ms {
            return Ok(());
        }
        let mut references = self.child_info_references()?;
        references.prune(now_ms);
        let rejection = ChildInfoRejection {
            frame: entry.frame,
            sequence: entry.sequence,
            message_id: entry.message_id,
            retire_at_ms,
            observed_at_ms: state.observed_at_ms,
        };
        if entry.staged_child_info {
            self.retain_child_info_rejection(state, &rejection, now_ms)?;
        }
        match references.add_rejection(rejection) {
            Ok(false) | Err(Error::Capacity) => Ok(()),
            Ok(true) => self.write_child_info_evidence(&references),
            Err(error) => Err(error),
        }
    }

    pub(super) fn reserve(
        &self,
        header: &SealedControlHeader,
        frame: ContentDigest,
        now_ms: u64,
    ) -> Result<(), Error> {
        // Every operation takes the floor lock before the journal lock.
        let _guard = self.floor.lock()?;
        let retained = read_floor(&self.floor, self.journal.scope, Some(now_ms))?;
        self.journal
            .reserve(header, frame, now_ms, retained, None, |next| {
                retained::advance(&self.floor, retained, next)
            })?;
        Ok(())
    }

    /// Keep a private ciphertext copy before the journal publishes a new
    /// reservation. The sender's outbox serializes unresolved deliveries, so
    /// one slot suffices between reservation and transcript correlation.
    pub(super) fn reserve_child_info(
        &self,
        header: &SealedControlHeader,
        wire: &[u8],
        now_ms: u64,
    ) -> Result<(), Error> {
        if header.plane != SealedControlPlane::AgentInternal {
            return Err(Error::NotAdmitted);
        }
        let _floor = self.floor.lock()?;
        let retained = read_floor(&self.floor, self.journal.scope, Some(now_ms))?;
        let state = self.current_reservations()?;
        let frame = ContentDigest::of(wire);
        if let Some(entry) = self.unassociated_child_info(&state, now_ms)? {
            return Err(
                if entry.frame == frame && entry.sequence == header.sequence {
                    Error::Duplicate
                } else {
                    Error::Capacity
                },
            );
        }
        self.journal
            .reserve(header, frame, now_ms, retained, Some(wire), |next| {
                retained::advance(&self.floor, retained, next)
            })?;
        Ok(())
    }

    fn unassociated_child_info<'a>(
        &self,
        state: &'a State,
        now_ms: u64,
    ) -> Result<Option<&'a Entry>, Error> {
        if now_ms < state.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        let Some(entry) = state.live.iter().rev().find(|row| row.staged_child_info) else {
            return Ok(None);
        };
        let recovery_floor = self.recovery_floor(state, now_ms)?;
        if now_ms >= entry.expires_at_ms {
            return Ok(None);
        }
        let references = self.child_info_references()?;
        let finalized = references
            .proofs
            .iter()
            .map(|row| (row.sequence, row.frame))
            .chain(
                references
                    .rejections
                    .iter()
                    .map(|row| (row.sequence, row.frame)),
            )
            .chain(
                recovery_floor
                    .consumed
                    .iter()
                    .chain(&recovery_floor.correlations)
                    .map(|row| (row.sequence, row.frame)),
            )
            .chain(
                recovery_floor
                    .rejections
                    .iter()
                    .map(|row| (row.sequence, row.frame)),
            )
            .filter(|(sequence, _)| *sequence == entry.sequence);
        let mut associated = false;
        for (_, frame) in finalized {
            if frame != entry.frame {
                return Err(Error::Conflict);
            }
            associated = true;
        }
        Ok((!associated).then_some(entry))
    }

    /// Read the exact encrypted payload reserved before a crash, without
    /// exposing bytes from a slot with no current replay checkpoint.
    pub fn staged_child_info(&self, now_ms: u64) -> Result<Option<Vec<u8>>, Error> {
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        let Some(entry) = self.unassociated_child_info(&state, now_ms)? else {
            if let Some(entry) = state.live.iter().rev().find(|row| row.staged_child_info)
                && now_ms >= entry.expires_at_ms
            {
                let mut floor = self.recovery_floor(&state, now_ms)?;
                if floor.observed_at_ms < entry.expires_at_ms {
                    floor.observe(now_ms);
                    self.retain_recovery_floor(&floor)?;
                }
            }
            self.journal.files.remove(CHILD_INFO_STAGED)?;
            return Ok(None);
        };
        let wire = self
            .journal
            .files
            .read(CHILD_INFO_STAGED, MAX_SEALED_CONTROL_FRAME_BYTES as u64)?;
        if ContentDigest::of(&wire) != entry.frame {
            return Err(Error::Conflict);
        }
        Ok(Some(wire))
    }

    pub(super) fn check_staged_child_info(
        &self,
        header: &SealedControlHeader,
        wire: &[u8],
        now_ms: u64,
    ) -> Result<(), Error> {
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        let entry = self
            .unassociated_child_info(&state, now_ms)?
            .ok_or(Error::NotAdmitted)?;
        if header.plane != SealedControlPlane::AgentInternal
            || &header.context_commitment != self.journal.scope.as_bytes()
            || header.sequence != entry.sequence
            || header.message_id != entry.message_id
            || header.expires_at_ms != entry.expires_at_ms
            || ContentDigest::of(wire) != entry.frame
        {
            return Err(Error::NotAdmitted);
        }
        Ok(())
    }

    /// Record the exact expected transcript row before queuing decrypted
    /// information. A journal reservation alone carries no outcome evidence.
    pub fn record_child_info_reference(
        &self,
        wire: &[u8],
        item: ItemId,
        result_digest: ContentDigest,
        now_ms: u64,
        retire_at_ms: u64,
    ) -> Result<(), Error> {
        let frame = SealedControlFrame::decode(wire).map_err(|_| Error::NotAdmitted)?;
        let header = frame.header();
        if header.plane != SealedControlPlane::AgentInternal
            || &header.context_commitment != self.journal.scope.as_bytes()
            || now_ms >= header.expires_at_ms
            || now_ms >= retire_at_ms
        {
            return Err(Error::NotAdmitted);
        }
        let digest = ContentDigest::of(wire);
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        if self
            .recovery_floor(&state, now_ms)?
            .rejections
            .iter()
            .any(|row| row.sequence == header.sequence)
        {
            return Err(Error::Conflict);
        }
        let Some(reservation) = state.live.iter().find(|entry| {
            entry.frame == digest
                && entry.sequence == header.sequence
                && entry.message_id == header.message_id
                && entry.expires_at_ms == header.expires_at_ms
        }) else {
            return Err(Error::NotAdmitted);
        };
        let mut references = self.child_info_references()?;
        references.prune(now_ms);
        let mut reference = ChildInfoTranscriptReference {
            frame: digest,
            sequence: header.sequence,
            message_id: header.message_id,
            retire_at_ms,
            slot: None,
            item,
            result_digest,
        };
        if let Some(existing) = references
            .proofs
            .iter()
            .find(|row| row.sequence == header.sequence)
        {
            reference.slot = existing.slot;
            if existing != &reference {
                return Err(Error::Conflict);
            }
            if reservation.staged_child_info {
                self.retain_child_info_correlation(&state, &reference, now_ms)?;
            }
            return Ok(());
        }
        if references
            .rejections
            .iter()
            .any(|entry| entry.sequence == header.sequence)
        {
            return Err(Error::Conflict);
        }
        if references.proofs.len() + references.rejections.len() >= MAX_ACTIVE {
            return Err(Error::Capacity);
        }
        let used: BTreeSet<_> = references
            .proofs
            .iter()
            .filter_map(|row| row.slot)
            .collect();
        let slot = (0..MAX_ACTIVE)
            .filter_map(|index| u8::try_from(index).ok())
            .find(|slot| !used.contains(slot))
            .ok_or(Error::Capacity)?;
        self.journal.files.write(
            &child_info_slot(slot),
            wire,
            MAX_SEALED_CONTROL_FRAME_BYTES as u64,
        )?;
        reference.slot = Some(slot);
        references.proofs.push(reference.clone());
        self.write_child_info_evidence(&references)?;
        if reservation.staged_child_info {
            self.retain_child_info_correlation(&state, &reference, now_ms)?;
        }
        Ok(())
    }

    /// Record a rejection before any transcript correlation or enqueue.
    /// Only the receiver that handled the frame may designate this outcome.
    pub fn record_child_info_rejection(
        &self,
        wire: &[u8],
        now_ms: u64,
        retire_at_ms: u64,
    ) -> Result<(), Error> {
        let frame = SealedControlFrame::decode(wire).map_err(|_| Error::NotAdmitted)?;
        let header = frame.header();
        if header.plane != SealedControlPlane::AgentInternal
            || &header.context_commitment != self.journal.scope.as_bytes()
            || !(header.issued_at_ms..header.expires_at_ms).contains(&now_ms)
            || retire_at_ms <= now_ms
        {
            return Err(Error::NotAdmitted);
        }
        let digest = ContentDigest::of(wire);
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        let Some(reservation) = state.live.iter().find(|entry| {
            entry.frame == digest
                && entry.sequence == header.sequence
                && entry.message_id == header.message_id
                && entry.expires_at_ms == header.expires_at_ms
        }) else {
            return Err(Error::NotAdmitted);
        };
        let mut references = self.child_info_references()?;
        references.prune(now_ms);
        let rejection = ChildInfoRejection {
            frame: digest,
            sequence: header.sequence,
            message_id: header.message_id,
            retire_at_ms,
            observed_at_ms: now_ms,
        };
        let changed = references.add_rejection(rejection.clone())?;
        if reservation.staged_child_info {
            self.retain_child_info_rejection(&state, &rejection, now_ms)?;
        }
        if changed {
            self.write_child_info_evidence(&references)?;
        }
        Ok(())
    }

    /// Return a limited batch of current correlations with recovery ciphertext.
    /// The replay floor is checked independently. Expiring or retiring the
    /// ciphertext preserves the transcript reference needed for a receipt.
    pub fn pending_child_info(
        &self,
        now_ms: u64,
        after: Option<u64>,
    ) -> Result<Vec<PendingChildInfo>, Error> {
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        if now_ms < state.observed_at_ms {
            return Err(Error::NotAdmitted);
        }
        let mut recovery_floor = self.recovery_floor(&state, now_ms)?;
        let mut references = self.child_info_references()?;
        let mut expired = Vec::new();
        for row in &mut references.proofs {
            if row.slot.is_some()
                && (recovery_floor.blocks(row)
                    || !child_info_reservation_is_live(&state, row, now_ms))
            {
                expired.extend(row.slot.take());
            }
        }
        if !expired.is_empty() {
            recovery_floor.observe(now_ms);
            self.retain_recovery_floor(&recovery_floor)?;
            references.prune(now_ms);
            for slot in expired {
                self.journal.files.remove(&child_info_slot(slot))?;
            }
            self.write_child_info_evidence(&references)?;
        }
        let mut candidates: Vec<_> = references
            .proofs
            .into_iter()
            .filter(|row| {
                row.slot.is_some() && after.is_none_or(|sequence| row.sequence > sequence)
            })
            .collect();
        candidates.sort_unstable_by_key(|row| row.sequence);
        candidates
            .into_iter()
            .take(REPLAY_BATCH)
            .map(|reference| {
                let slot = reference.slot.ok_or(Error::Storage)?;
                let ciphertext = self.journal.files.read(
                    &child_info_slot(slot),
                    MAX_SEALED_CONTROL_FRAME_BYTES as u64,
                )?;
                if reference.frame != ContentDigest::of(&ciphertext) {
                    return Err(Error::Conflict);
                }
                Ok(PendingChildInfo {
                    reference,
                    ciphertext,
                })
            })
            .collect()
    }

    /// Retire the recovery copy after the owning domain confirms durable
    /// consumption. The reference remains usable for a signed receipt.
    pub fn retire_child_info_ciphertext(
        &self,
        reference: &ChildInfoTranscriptReference,
        now_ms: u64,
    ) -> Result<(), Error> {
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        let mut recovery_floor = self.recovery_floor(&state, now_ms)?;
        let mut references = self.child_info_references()?;
        let slot = references
            .proofs
            .iter_mut()
            .find(|row| &**row == reference)
            .and_then(|row| row.slot.take());
        if let Some(slot) = slot {
            recovery_floor.observe(now_ms);
            if now_ms < reference.retire_at_ms && !recovery_floor.blocks(reference) {
                if recovery_floor.consumed.len() >= MAX_ACTIVE {
                    return Err(Error::Capacity);
                }
                recovery_floor
                    .correlations
                    .retain(|row| row.sequence != reference.sequence);
                recovery_floor.consumed.push(RetainedChildInfo {
                    sequence: reference.sequence,
                    frame: reference.frame,
                    retain_until_ms: reference.retire_at_ms,
                });
            }
            self.retain_recovery_floor(&recovery_floor)?;
            self.journal.files.remove(&child_info_slot(slot))?;
            self.write_child_info_evidence(&references)?;
        }
        Ok(())
    }

    pub(super) fn check_child_info_recovery(
        &self,
        header: &SealedControlHeader,
        wire: &[u8],
        reference: &ChildInfoTranscriptReference,
        now_ms: u64,
    ) -> Result<(), Error> {
        if header.plane != SealedControlPlane::AgentInternal
            || &header.context_commitment != self.journal.scope.as_bytes()
            || reference.frame != ContentDigest::of(wire)
            || reference.sequence != header.sequence
            || reference.message_id != header.message_id
            || reference.slot.is_none()
        {
            return Err(Error::NotAdmitted);
        }
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        if !child_info_reservation_is_live(&state, reference, now_ms)
            || self.recovery_floor(&state, now_ms)?.blocks(reference)
            || !self.child_info_references()?.proofs.contains(reference)
        {
            return Err(Error::NotAdmitted);
        }
        if state
            .live
            .iter()
            .any(|entry| entry.sequence == reference.sequence && entry.staged_child_info)
        {
            self.retain_child_info_correlation(&state, reference, now_ms)?;
        }
        Ok(())
    }

    fn recovery_floor(&self, state: &State, now_ms: u64) -> Result<ChildInfoRecoveryFloor, Error> {
        let floor = match self
            .floor
            .read_optional(CHILD_INFO_RECOVERY_FLOOR, MAX_RECOVERY_FLOOR_BYTES)?
        {
            Some(data) => serde_json::from_slice::<ChildInfoRecoveryFloor>(&data)
                .map_err(|_| Error::Storage)?,
            None => ChildInfoRecoveryFloor {
                scope: self.journal.scope,
                observed_at_ms: 0,
                consumed: Vec::new(),
                correlations: Vec::new(),
                rejections: Vec::new(),
            },
        };
        floor.check(state, now_ms)?;
        Ok(floor)
    }

    fn retain_recovery_floor(&self, floor: &ChildInfoRecoveryFloor) -> Result<(), Error> {
        let data = serde_json::to_vec(floor).map_err(|_| Error::Storage)?;
        self.floor
            .write(CHILD_INFO_RECOVERY_FLOOR, &data, MAX_RECOVERY_FLOOR_BYTES)
    }

    fn retain_child_info_rejection(
        &self,
        state: &State,
        rejection: &ChildInfoRejection,
        now_ms: u64,
    ) -> Result<(), Error> {
        let mut floor = self.recovery_floor(state, now_ms)?;
        if let Some(prior) = floor
            .rejections
            .iter()
            .find(|row| row.sequence == rejection.sequence)
        {
            return if prior == rejection {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        if floor
            .consumed
            .iter()
            .chain(&floor.correlations)
            .any(|row| row.sequence == rejection.sequence)
        {
            return Err(Error::Conflict);
        }
        floor.observe(now_ms);
        if floor.rejections.len() >= MAX_ACTIVE {
            return Err(Error::Capacity);
        }
        floor.rejections.push(rejection.clone());
        floor.check(state, now_ms)?;
        self.retain_recovery_floor(&floor)
    }

    fn retain_child_info_correlation(
        &self,
        state: &State,
        reference: &ChildInfoTranscriptReference,
        now_ms: u64,
    ) -> Result<(), Error> {
        let mut floor = self.recovery_floor(state, now_ms)?;
        if let Some(prior) = floor
            .correlations
            .iter()
            .chain(&floor.consumed)
            .find(|row| row.sequence == reference.sequence)
        {
            return if prior.frame == reference.frame
                && prior.retain_until_ms == reference.retire_at_ms
            {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        if floor.blocks(reference) {
            return Err(Error::Conflict);
        }
        floor.observe(now_ms);
        if floor.correlations.len() >= MAX_ACTIVE {
            return Err(Error::Capacity);
        }
        floor.correlations.push(RetainedChildInfo {
            sequence: reference.sequence,
            frame: reference.frame,
            retain_until_ms: reference.retire_at_ms,
        });
        floor.check(state, now_ms)?;
        self.retain_recovery_floor(&floor)
    }

    fn write_child_info_evidence(&self, references: &ChildInfoReferences) -> Result<(), Error> {
        references.check(self.journal.scope)?;
        let bytes = serde_json::to_vec(references).map_err(|_| Error::Storage)?;
        self.journal.files.write(
            CHILD_INFO_REFERENCES,
            &bytes,
            MAX_CHILD_INFO_REFERENCES_BYTES,
        )
    }

    /// Read the exact frame's durable reconciliation evidence. Transcript
    /// correlations still require a matching recipient archive row.
    pub fn child_info_evidence(
        &self,
        wire: &[u8],
        now_ms: u64,
    ) -> Result<Option<ChildInfoEvidence>, Error> {
        let _floor = self.floor.lock()?;
        let state = self.current_reservations()?;
        self.child_info_evidence_locked(wire, now_ms, &state)
    }

    fn child_info_evidence_locked(
        &self,
        wire: &[u8],
        now_ms: u64,
        state: &State,
    ) -> Result<Option<ChildInfoEvidence>, Error> {
        let frame = SealedControlFrame::decode(wire).map_err(|_| Error::NotAdmitted)?;
        let header = frame.header();
        if header.plane != SealedControlPlane::AgentInternal
            || &header.context_commitment != self.journal.scope.as_bytes()
        {
            return Err(Error::NotAdmitted);
        }
        let digest = ContentDigest::of(wire);
        if header.sequence >= state.next_sequence {
            return Ok(None);
        }
        if let Some(rejection) = self
            .recovery_floor(state, now_ms)?
            .rejections
            .into_iter()
            .find(|row| row.sequence == header.sequence && now_ms < row.retire_at_ms)
        {
            return Ok(
                (rejection.frame == digest && rejection.message_id == header.message_id)
                    .then_some(ChildInfoEvidence::Rejected(rejection)),
            );
        }
        let references = self.child_info_references()?;
        if let Some(rejection) = references.rejections.into_iter().find(|entry| {
            entry.frame == digest
                && entry.sequence == header.sequence
                && entry.message_id == header.message_id
                && (entry.observed_at_ms..entry.retire_at_ms).contains(&now_ms)
        }) {
            return Ok(Some(ChildInfoEvidence::Rejected(rejection)));
        }
        Ok(references
            .proofs
            .into_iter()
            .find(|entry| {
                entry.frame == digest
                    && entry.sequence == header.sequence
                    && entry.message_id == header.message_id
                    && now_ms < entry.retire_at_ms
            })
            .map(ChildInfoEvidence::Transcript))
    }

    pub fn child_info_reference(
        &self,
        wire: &[u8],
        now_ms: u64,
    ) -> Result<Option<ChildInfoTranscriptReference>, Error> {
        Ok(match self.child_info_evidence(wire, now_ms)? {
            Some(ChildInfoEvidence::Transcript(reference)) => Some(reference),
            _ => None,
        })
    }

    fn current_reservations(&self) -> Result<State, Error> {
        Ok(self.current_snapshot()?.0)
    }

    fn current_snapshot(&self) -> Result<(State, retained::Floor), Error> {
        let floor = read_floor_record(&self.floor, self.journal.scope)?;
        let (state, head) = self.journal.snapshot()?;
        if floor.checkpoint() != head {
            return Err(Error::Uncertain);
        }
        Ok((state, floor))
    }

    fn child_info_references(&self) -> Result<ChildInfoReferences, Error> {
        let references = match self
            .journal
            .files
            .read_optional(CHILD_INFO_REFERENCES, MAX_CHILD_INFO_REFERENCES_BYTES)?
        {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?,
            None => ChildInfoReferences {
                scope: self.journal.scope,
                proofs: Vec::new(),
                rejections: Vec::new(),
            },
        };
        references.check(self.journal.scope)?;
        self.journal.files.sync()?;
        Ok(references)
    }
}

fn child_info_reservation_is_live(
    state: &State,
    reference: &ChildInfoTranscriptReference,
    now_ms: u64,
) -> bool {
    now_ms >= state.observed_at_ms
        && now_ms < reference.retire_at_ms
        && state.live.iter().any(|entry| {
            entry.sequence == reference.sequence
                && entry.message_id == reference.message_id
                && entry.frame == reference.frame
                && now_ms < entry.expires_at_ms
        })
}

pub(super) fn separate_paths(journal: &Path, floor: &Path) -> Result<(PathBuf, PathBuf), Error> {
    fn canonical_name(path: &Path) -> Result<PathBuf, Error> {
        if !path.is_absolute() {
            return Err(Error::NotAdmitted);
        }
        let parent = path.parent().ok_or(Error::Storage)?;
        let exact = parent.canonicalize().map_err(|_| Error::Storage)?;
        if exact != parent {
            return Err(Error::Storage);
        }
        Ok(exact.join(path.file_name().ok_or(Error::Storage)?))
    }
    let journal = canonical_name(journal)?;
    let floor = canonical_name(floor)?;
    if journal.starts_with(&floor) || floor.starts_with(&journal) {
        return Err(Error::Conflict);
    }
    Ok((journal, floor))
}

fn read_floor(
    files: &PrivateDirectory,
    scope: ContentDigest,
    admission_ms: Option<u64>,
) -> Result<SealedDeliveryCheckpoint, Error> {
    read_floor_record(files, scope)?.validated_checkpoint(files, admission_ms)
}

fn read_floor_record(
    files: &PrivateDirectory,
    scope: ContentDigest,
) -> Result<retained::Floor, Error> {
    if files
        .read_optional(INITIALIZING, MAX_FLOOR_BYTES)?
        .is_some()
    {
        return Err(Error::Uncertain);
    }
    let record: retained::Floor =
        serde_json::from_slice(&files.read(FLOOR, MAX_FLOOR_BYTES)?).map_err(|_| Error::Storage)?;
    if record.checkpoint().scope != scope || scope.as_bytes() == &[0; 32] {
        return Err(Error::NotAdmitted);
    }
    files.dir.sync_all().map_err(|_| Error::Uncertain)?;
    Ok(record)
}

pub(super) struct GenesisRecord<'a> {
    pub(super) name: &'static str,
    pub(super) bytes: &'a [u8],
    pub(super) limit: u64,
}

/// Retain the exact first-write intent on the independent floor before
/// creating the journal. Only this intent permits completing a partial pair.
pub(super) fn initialize_unpublished_pair(
    journal_path: &Path,
    floor_path: &Path,
    scope: ContentDigest,
    role: JournalRole,
    initializing: &str,
    state: GenesisRecord<'_>,
    checkpoint: GenesisRecord<'_>,
) -> Result<(PrivateDirectory, PrivateDirectory), Error> {
    let (floor, floor_parent) = PrivateDirectory::open_or_create_unpublished(floor_path)?;
    let _floor = floor.lock()?;
    let floor = match role {
        JournalRole::Recipient => floor.protected(JournalRole::Receipts, scope, true)?,
        JournalRole::Enrollment => floor.protected(JournalRole::EnrollmentFloor, scope, true)?,
        JournalRole::Sender => floor,
        _ => return Err(Error::NotAdmitted),
    };
    let intent = floor.read_optional(initializing, checkpoint.limit)?;
    let retained = floor.read_optional(checkpoint.name, checkpoint.limit)?;
    if [&intent, &retained]
        .into_iter()
        .flatten()
        .any(|bytes| bytes.as_slice() != checkpoint.bytes)
    {
        return Err(Error::Conflict);
    }

    if intent.is_none() && retained.is_some() {
        let journal = PrivateDirectory::open(journal_path)?.protected(role, scope, false)?;
        journal.require_distinct(&floor)?;
        let _journal = journal.lock()?;
        if journal.read(state.name, state.limit)?.as_slice() != state.bytes {
            return Err(Error::Conflict);
        }
        floor.sync()?;
        return Ok((journal, floor));
    }
    if intent.is_none() {
        match journal_path.symlink_metadata() {
            Ok(_) => return Err(Error::Conflict),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Error::Storage),
        }
        floor.write(initializing, checkpoint.bytes, checkpoint.limit)?;
    }
    floor.sync()?;
    floor_parent.sync_all().map_err(|_| Error::Uncertain)?;

    let (journal, journal_parent) = PrivateDirectory::open_or_create_unpublished(journal_path)?;
    journal.require_distinct(&floor)?;
    let _journal = journal.lock()?;
    let journal = journal.protected(role, scope, true)?;
    match journal.read_optional(state.name, state.limit)? {
        Some(existing) if existing.as_slice() != state.bytes => return Err(Error::Conflict),
        Some(_) => journal.sync()?,
        None => journal.write(state.name, state.bytes, state.limit)?,
    }
    journal_parent.sync_all().map_err(|_| Error::Uncertain)?;
    if retained.is_none() {
        floor.write(checkpoint.name, checkpoint.bytes, checkpoint.limit)?;
    }
    floor.remove(initializing)?;
    Ok((journal, floor))
}

fn write_floor(
    files: &PrivateDirectory,
    checkpoint: SealedDeliveryCheckpoint,
) -> Result<(), Error> {
    let bytes = serde_json::to_vec(&checkpoint).map_err(|_| Error::Storage)?;
    files.write(FLOOR, &bytes, MAX_FLOOR_BYTES)
}

pub(super) struct PrivateDirectory {
    root: PathBuf,
    dir: File,
    writer: File,
    custody: Option<custody::Custody>,
}

impl PrivateDirectory {
    pub(super) fn require_distinct(&self, other: &Self) -> Result<(), Error> {
        self.require_other(&other.dir)
    }

    /// Refuse a directory that is this one under any name.
    pub(super) fn require_other(&self, other: &File) -> Result<(), Error> {
        let local = self.dir.metadata().map_err(|_| Error::Storage)?;
        let other = other.metadata().map_err(|_| Error::Storage)?;
        if (local.dev(), local.ino()) == (other.dev(), other.ino()) {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub(super) fn create(root: &Path) -> Result<(Self, File), Error> {
        Self::create_with_policy(root, false)
    }

    /// Only for an unpublished reservation, under its provisioning fence, or
    /// after the caller has refused an existing directory that is not its own.
    pub(super) fn open_or_create_unpublished(root: &Path) -> Result<(Self, File), Error> {
        Self::create_with_policy(root, true)
    }

    fn create_with_policy(root: &Path, resume: bool) -> Result<(Self, File), Error> {
        if !root.is_absolute() {
            return Err(Error::NotAdmitted);
        }
        let parent = root.parent().ok_or(Error::Storage)?;
        let name = Path::new(root.file_name().ok_or(Error::Storage)?);
        let parent = File::from(open_dir_nofollow(parent).map_err(|_| Error::Storage)?);
        ensure_owned_directory(&parent).map_err(|_| Error::Storage)?;
        if parent.metadata().map_err(|_| Error::Storage)?.mode() & 0o022 != 0 {
            return Err(Error::Storage);
        }
        if !mkdir_at(parent.as_fd(), name, 0o700).map_err(|_| Error::Storage)? && !resume {
            return Err(Error::Conflict);
        }
        let dir = open_dir_at(parent.as_fd(), name).map_err(|_| Error::Storage)?;
        let files = Self::from_dir(
            root,
            dir,
            if resume {
                OpenMode {
                    create: true,
                    ..OpenMode::read_write()
                }
            } else {
                OpenMode {
                    read: true,
                    ..OpenMode::write_create_new(0o600)
                }
            },
        )?;
        files.writer.sync_all().map_err(|_| Error::Storage)?;
        Ok((files, parent))
    }

    pub(super) fn open(root: &Path) -> Result<Self, Error> {
        if !root.is_absolute() {
            return Err(Error::NotAdmitted);
        }
        let dir = File::from(open_dir_nofollow(root).map_err(|_| Error::Storage)?);
        Self::from_dir(root, dir, OpenMode::read_write())
    }

    fn from_dir(root: &Path, dir: File, mode: OpenMode) -> Result<Self, Error> {
        check_dir(&dir)?;
        let writer =
            open_beneath(dir.as_fd(), Path::new(LOCK), mode).map_err(|_| Error::Storage)?;
        check_file(&writer)?;
        Ok(Self {
            root: root.into(),
            dir,
            writer,
            custody: None,
        })
    }

    fn check_location(&self) -> Result<(), Error> {
        if let Some(key) = &self.custody {
            key.check()?;
        }
        let named = File::from(open_dir_nofollow(&self.root).map_err(|_| Error::Storage)?);
        check_dir(&named)?;
        let found = named.metadata().map_err(|_| Error::Storage)?;
        let prior = self.dir.metadata().map_err(|_| Error::Storage)?;
        if (found.dev(), found.ino()) != (prior.dev(), prior.ino()) {
            return Err(Error::Storage);
        }
        if !same_file_at(self.dir.as_fd(), Path::new(LOCK), &self.writer)
            .map_err(|_| Error::Storage)?
        {
            return Err(Error::Storage);
        }
        Ok(())
    }

    pub(super) fn lock(&self) -> Result<File, Error> {
        let lock = open_beneath(self.dir.as_fd(), Path::new(LOCK), OpenMode::read_write())
            .map_err(|_| Error::Storage)?;
        check_file(&lock)?;
        lock.try_lock().map_err(|_| Error::Conflict)?;
        self.check_location()?;
        if !same_file_at(self.dir.as_fd(), Path::new(LOCK), &lock).map_err(|_| Error::Storage)? {
            return Err(Error::Storage);
        }
        Ok(lock)
    }

    pub(super) fn sync(&self) -> Result<(), Error> {
        self.dir.sync_all().map_err(|_| Error::Uncertain)
    }

    /// Every entry name, sorted, including the lock and temporary files.
    pub(super) fn names(&self) -> Result<Vec<OsString>, Error> {
        self.check_location()?;
        read_dir_names(self.dir.as_fd()).map_err(|_| Error::Storage)
    }

    pub(super) fn read(&self, name: &str, limit: u64) -> Result<Vec<u8>, Error> {
        self.read_optional(name, limit)?.ok_or(Error::Storage)
    }

    pub(super) fn read_optional(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>, Error> {
        let Some(key) = &self.custody else {
            // Only a commitment-only sender floor or an offline upgrade reader.
            return self.raw_optional(name, limit);
        };
        self.raw_optional(
            name,
            limit
                .checked_add(custody::OVERHEAD)
                .ok_or(Error::Capacity)?,
        )?
        .map(|wire| key.open(name, &wire, limit))
        .transpose()
    }

    fn raw_optional(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>, Error> {
        self.check_location()?;
        let mut file = match open_beneath(self.dir.as_fd(), Path::new(name), OpenMode::read_only())
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Error::Storage),
        };
        check_file(&file)?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Storage)?;
        if u64::try_from(bytes.len()).map_or(true, |length| length > limit)
            || !same_file_at(self.dir.as_fd(), Path::new(name), &file)
                .map_err(|_| Error::Storage)?
        {
            return Err(Error::Storage);
        }
        Ok(Some(bytes))
    }

    pub(super) fn remove(&self, name: &str) -> Result<(), Error> {
        self.check_location()?;
        match unlink_at(self.dir.as_fd(), Path::new(name)) {
            Ok(()) => self.sync(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(Error::Storage),
        }
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8], limit: u64) -> Result<(), Error> {
        self.check_location()?;
        if u64::try_from(bytes.len()).map_or(true, |length| length > limit) {
            return Err(Error::Capacity);
        }
        let sealed = self
            .custody
            .as_ref()
            .map(|key| key.seal(name, bytes))
            .transpose()?;
        let bytes = sealed.as_deref().unwrap_or(bytes);
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(name),
            bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(|_| Error::Storage)?
        {
            AtomicWriteOutcome::Committed => self.check_location().map_err(|_| Error::Uncertain),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(Error::Uncertain),
        }
    }
}

pub(super) fn check_dir(dir: &File) -> Result<(), Error> {
    ensure_owned_directory(dir).map_err(|_| Error::Storage)?;
    if dir.metadata().map_err(|_| Error::Storage)?.mode() & 0o077 != 0 {
        return Err(Error::Storage);
    }
    Ok(())
}

fn check_file(file: &File) -> Result<(), Error> {
    ensure_private_regular(file).map_err(|_| Error::Storage)?;
    if file.metadata().map_err(|_| Error::Storage)?.nlink() != 1 {
        return Err(Error::Storage);
    }
    Ok(())
}

fn write_state(files: &PrivateDirectory, state: &State) -> Result<SealedDeliveryCheckpoint, Error> {
    let bytes = serde_json::to_vec(state).map_err(|_| Error::Storage)?;
    files.write(STATE, &bytes, MAX_BYTES)?;
    Ok(state.checkpoint(&bytes))
}

#[cfg(test)]
mod tests {
    use harw_protocol::e2ee::SealedControlPlane;

    #[test]
    fn recipient_genesis_can_finish_an_interrupted_publication() -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let journal_path = temporary.path().join("journal");
        let floor_path = temporary.path().join("floor");
        let scope = ContentDigest::of(b"recipient genesis");
        let (floor, _) = PrivateDirectory::create(&floor_path)?;
        let floor = floor.protected(JournalRole::Receipts, scope, true)?;
        let state = State {
            version: VERSION,
            scope,
            next_sequence: 0,
            previous: None,
            observed_at_ms: 0,
            live: Vec::new(),
        };
        let wire = serde_json::to_vec(&state).map_err(|_| Error::Storage)?;
        let checkpoint = state.checkpoint(&wire);
        write_floor(&floor, checkpoint)?;
        let retained = floor.read(FLOOR, MAX_FLOOR_BYTES)?;
        floor.write(INITIALIZING, &retained, MAX_FLOOR_BYTES)?;
        assert!(SealedDeliveryLedger::reopen(&journal_path, &floor_path, scope).is_err());
        SealedDeliveryLedger::initialize_unpublished(&journal_path, &floor_path, scope)?;
        assert!(SealedDeliveryLedger::reopen(&journal_path, &floor_path, scope).is_ok());
        let journal = PrivateDirectory::open(&journal_path)?;
        journal.remove(STATE)?;
        assert!(
            SealedDeliveryLedger::initialize_unpublished(&journal_path, &floor_path, scope)
                .is_err()
        );
        Ok(())
    }

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn header(scope: ContentDigest, sequence: u64) -> SealedControlHeader {
        SealedControlHeader {
            plane: SealedControlPlane::Client,
            sender_credential: [1; 32],
            recipient_credential: [2; 32],
            context_commitment: *scope.as_bytes(),
            message_id: [3; 16],
            issued_at_ms: 10,
            expires_at_ms: 100,
            sequence,
            envelope_len: 1,
        }
    }

    #[test]
    fn staged_child_information_recovers_only_the_exact_reservation_after_restart() -> TestResult {
        use harw_protocol::e2ee::SEALED_CONTROL_SIGNATURE_BYTES;

        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"staged recipient context");
        let mut frame_header = header(scope, 0);
        frame_header.plane = SealedControlPlane::AgentInternal;
        let wire =
            SealedControlFrame::encode(&frame_header, b"c", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
                .map_err(|_| Error::Storage)?;
        let mut next = frame_header.clone();
        next.sequence = 1;
        next.message_id[0] ^= 1;
        let next_wire =
            SealedControlFrame::encode(&next, b"d", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
                .map_err(|_| Error::Storage)?;

        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        ledger.reserve_child_info(&frame_header, &wire, 20)?;
        drop(ledger);
        let ledger = SealedDeliveryLedger::reopen(&journal, &floor, scope)?;
        assert_eq!(
            ledger.staged_child_info(22)?.as_deref(),
            Some(wire.as_slice())
        );
        std::fs::write(journal.join(CHILD_INFO_STAGED), &next_wire)?;
        assert!(ledger.staged_child_info(22).is_err());
        ledger.journal.files.write(
            CHILD_INFO_STAGED,
            &next_wire,
            MAX_SEALED_CONTROL_FRAME_BYTES as u64,
        )?;
        assert_eq!(ledger.staged_child_info(22).err(), Some(Error::Conflict));
        ledger.journal.files.write(
            CHILD_INFO_STAGED,
            &wire,
            MAX_SEALED_CONTROL_FRAME_BYTES as u64,
        )?;
        assert_eq!(
            ledger.reserve_child_info(&frame_header, &wire, 22).err(),
            Some(Error::Duplicate)
        );
        assert_eq!(
            ledger.reserve_child_info(&next, &next_wire, 22).err(),
            Some(Error::Capacity)
        );
        assert!(ledger.pending_child_info(22, None)?.is_empty());
        assert!(
            ledger
                .check_staged_child_info(&frame_header, &next_wire, 22)
                .is_err()
        );
        ledger.check_staged_child_info(&frame_header, &wire, 22)?;
        let item = ItemId::new();
        let result = ContentDigest::of(b"recovered result");
        ledger.record_child_info_reference(&wire, item.clone(), result, 22, 200)?;

        assert!(ledger.staged_child_info(23)?.is_none());
        assert!(!journal.join(CHILD_INFO_STAGED).exists());
        assert!(
            ledger
                .check_staged_child_info(&frame_header, &wire, 23)
                .is_err()
        );
        let pending = ledger.pending_child_info(23, None)?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].reference.item, item);
        assert_eq!(pending[0].reference.result_digest, result);
        ledger.reserve_child_info(&next, &next_wire, 23)?;
        ledger.record_child_info_rejection(&next_wire, 24, 200)?;
        // A restored journal spool can lack both the prior correlation and
        // the newer rejection. The independent floor still fences both.
        std::fs::remove_file(journal.join(CHILD_INFO_REFERENCES))?;
        assert_eq!(
            ledger.record_child_info_rejection(&wire, 25, 200).err(),
            Some(Error::Conflict)
        );
        assert!(matches!(
            ledger.child_info_evidence(&next_wire, 25)?,
            Some(ChildInfoEvidence::Rejected(_))
        ));
        assert!(
            ledger
                .check_staged_child_info(&next, &next_wire, 25)
                .is_err()
        );
        assert_eq!(
            ledger
                .record_child_info_reference(&next_wire, ItemId::new(), result, 25, 200)
                .err(),
            Some(Error::Conflict)
        );
        assert!(ledger.staged_child_info(100)?.is_none());
        assert_eq!(ledger.staged_child_info(99).err(), Some(Error::NotAdmitted));
        Ok(())
    }

    #[test]
    fn correlated_ciphertext_recovers_after_restart_and_a_restored_spool_cannot_reopen_consumed_data()
    -> TestResult {
        use harw_protocol::e2ee::SEALED_CONTROL_SIGNATURE_BYTES;

        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"authorized child information");
        let mut frame_header = header(scope, 0);
        frame_header.plane = SealedControlPlane::AgentInternal;
        // The adapter verifies signatures before reserve. This fixture tests only storage.
        let wire =
            SealedControlFrame::encode(&frame_header, b"c", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
                .map_err(|_| Error::Storage)?;
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        ledger.reserve(&frame_header, ContentDigest::of(&wire), 20)?;
        assert!(ledger.pending_child_info(21, None)?.is_empty());
        let item = ItemId::new();
        let digest = ContentDigest::of(b"committed result");
        ledger.record_child_info_reference(&wire, item.clone(), digest, 21, 200)?;
        let references = std::fs::read(journal.join(CHILD_INFO_REFERENCES))?;
        let slot = journal.join(child_info_slot(0));
        let stored_slot = std::fs::read(&slot)?;
        assert_ne!(stored_slot, wire);
        let orphan = journal.join(child_info_slot(1));
        std::fs::copy(&slot, &orphan)?;
        drop(ledger);

        let ledger = SealedDeliveryLedger::reconcile_child_info_interrupted(
            &journal, &floor, scope, 25, 300, 100,
        )?;
        assert!(
            !orphan.exists(),
            "unreferenced ciphertext from an interrupted write"
        );
        assert_eq!(std::fs::read(&slot)?, stored_slot);
        let mut batch = ledger.pending_child_info(25, None)?;
        assert_eq!(batch.len(), 1);
        let pending = batch.pop().ok_or(Error::Storage)?;
        assert_eq!(pending.sequence(), 0);
        assert_eq!(pending.ciphertext, wire);
        assert_eq!(pending.reference.item, item);
        assert_eq!(pending.reference.result_digest, digest);
        assert!(ledger.pending_child_info(25, Some(0))?.is_empty());
        ledger.check_child_info_recovery(&frame_header, &wire, &pending.reference, 25)?;
        assert!(
            ledger
                .check_child_info_recovery(
                    &frame_header,
                    b"different frame",
                    &pending.reference,
                    25
                )
                .is_err()
        );
        assert_eq!(
            ledger
                .reserve(&frame_header, ContentDigest::of(&wire), 25)
                .err(),
            Some(Error::Duplicate)
        );
        ledger.retire_child_info_ciphertext(&pending.reference, 26)?;
        assert!(!slot.exists());
        assert!(ledger.child_info_reference(&wire, 27)?.is_some());

        // Simulate a crash after the unlink and before the reference update.
        std::fs::write(journal.join(CHILD_INFO_REFERENCES), &references)?;
        assert!(ledger.pending_child_info(27, None)?.is_empty());
        assert!(ledger.child_info_reference(&wire, 27)?.is_some());

        // Restore only the recipient spool, leaving the independent floor in place.
        std::fs::write(journal.join(CHILD_INFO_REFERENCES), &references)?;
        std::fs::write(&slot, &stored_slot)?;
        let mut permissions = std::fs::metadata(&slot)?.permissions();
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(0o600);
        std::fs::set_permissions(&slot, permissions)?;
        assert!(
            ledger
                .check_child_info_recovery(&frame_header, &wire, &pending.reference, 27)
                .is_err()
        );
        assert!(ledger.pending_child_info(27, None)?.is_empty());
        assert!(!slot.exists());
        assert!(ledger.child_info_reference(&wire, 27)?.is_some());
        Ok(())
    }

    #[test]
    fn expired_recovery_copy_is_retired_but_its_reference_survives() -> TestResult {
        use harw_protocol::e2ee::SEALED_CONTROL_SIGNATURE_BYTES;

        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"another child context");
        let mut frame_header = header(scope, 0);
        frame_header.plane = SealedControlPlane::AgentInternal;
        let wire =
            SealedControlFrame::encode(&frame_header, b"c", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
                .map_err(|_| Error::Storage)?;
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        ledger.reserve(&frame_header, ContentDigest::of(&wire), 20)?;
        ledger.record_child_info_reference(
            &wire,
            ItemId::new(),
            ContentDigest::of(b"result"),
            21,
            200,
        )?;
        assert!(ledger.pending_child_info(100, None)?.is_empty());
        assert!(ledger.child_info_reference(&wire, 100)?.is_some());
        assert!(!journal.join(child_info_slot(0)).exists());
        assert!(ledger.pending_child_info(99, None).is_err());
        Ok(())
    }

    #[test]
    fn restored_older_state_and_replayed_reservations_fail_closed() -> TestResult {
        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"authorized context");
        assert!(SealedDeliveryLedger::provision(&journal, &journal, scope).is_err());
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        let first = ledger.journal.checkpoint()?;
        let old_bytes = std::fs::read(journal.join(STATE))?;
        let frame = ContentDigest::of(b"first signed frame");
        assert_eq!(
            ledger.reserve(&header(scope, 1), frame, 20).err(),
            Some(Error::Sequence)
        );
        ledger.reserve(&header(scope, 0), frame, 20)?;
        let last = ledger.journal.checkpoint()?;
        assert!(last.covers(first));
        assert!(!first.covers(last));
        drop(ledger);

        assert!(SealedDeliveryLedger::provision(&journal, &floor, scope).is_err());
        let ledger = SealedDeliveryLedger::reopen(&journal, &floor, scope)?;
        assert_eq!(
            ledger.reserve(&header(scope, 0), frame, 21).err(),
            Some(Error::Duplicate)
        );
        assert_eq!(
            ledger
                .reserve(&header(scope, 0), ContentDigest::of(b"changed"), 21)
                .err(),
            Some(Error::Conflict),
        );
        assert_eq!(
            ledger.reserve(&header(scope, 1), frame, 21).err(),
            Some(Error::Conflict)
        );
        drop(ledger);
        std::fs::write(journal.join(STATE), old_bytes)?;
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_err());
        assert!(SealedDeliveryLedger::reconcile_interrupted(&journal, &floor, scope).is_err());
        Ok(())
    }

    #[test]
    fn exact_interrupted_child_reservation_keeps_its_rejection_across_a_second_crash() -> TestResult
    {
        use harw_protocol::e2ee::SEALED_CONTROL_SIGNATURE_BYTES;

        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"interrupted child context");
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        let prior = ledger.journal.checkpoint()?;
        let mut frame_header = header(scope, 0);
        frame_header.plane = SealedControlPlane::AgentInternal;
        let wire =
            SealedControlFrame::encode(&frame_header, b"c", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
                .map_err(|_| Error::Storage)?;
        let digest = ContentDigest::of(&wire);
        assert_eq!(
            ledger
                .journal
                .reserve(&frame_header, digest, 20, prior, None, |_| Err(
                    Error::Storage
                ))
                .err(),
            Some(Error::Uncertain),
        );
        assert_eq!(
            ledger.child_info_evidence(&wire, 23).err(),
            Some(Error::Uncertain)
        );
        {
            // Crash after writing the rejection but before advancing the floor.
            let _retained = ledger.floor.lock()?;
            let (state, _) = ledger.journal.snapshot()?;
            ledger.reject_interrupted_child_info(&state, prior, 23, 150, 100)?;
        }
        drop(ledger);
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_err());
        let ledger = SealedDeliveryLedger::reconcile_child_info_interrupted(
            &journal, &floor, scope, 24, 150, 100,
        )?;
        let Some(ChildInfoEvidence::Rejected(proof)) = ledger.child_info_evidence(&wire, 130)?
        else {
            return Err(Error::Storage.into());
        };
        assert_eq!(proof.frame, digest);
        assert_eq!(proof.observed_at_ms, 20);
        assert!(ledger.child_info_evidence(&wire, 150)?.is_none());
        assert!(ledger.pending_child_info(25, None)?.is_empty());
        assert_eq!(
            ledger.reserve(&frame_header, digest, 25).err(),
            Some(Error::Duplicate)
        );

        let mut next = frame_header.clone();
        next.sequence = 1;
        next.message_id[0] ^= 1;
        ledger.reserve(&next, ContentDigest::of(b"next signed frame"), 25)?;
        assert!(ledger.child_info_evidence(&wire, 26)?.is_some());
        Ok(())
    }

    #[test]
    fn mounted_child_recovery_never_invents_a_rejection_after_a_committed_floor() -> TestResult {
        use harw_protocol::e2ee::SEALED_CONTROL_SIGNATURE_BYTES;

        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"committed child context");
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        let mut frame_header = header(scope, 0);
        frame_header.plane = SealedControlPlane::AgentInternal;
        let wire =
            SealedControlFrame::encode(&frame_header, b"c", &[1; SEALED_CONTROL_SIGNATURE_BYTES])
                .map_err(|_| Error::Storage)?;
        ledger.reserve(&frame_header, ContentDigest::of(&wire), 20)?;
        ledger.reconcile_child_info_head(22, 200, 100)?;
        assert!(ledger.child_info_evidence(&wire, 22)?.is_none());
        assert!(ledger.pending_child_info(23, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn interrupted_floor_commit_needs_reconciliation_and_consumes_the_frame() -> TestResult {
        let parent = tempfile::tempdir()?;
        let journal = parent.path().join("journal");
        let floor = parent.path().join("floor");
        let scope = ContentDigest::of(b"authorized context");
        let ledger = SealedDeliveryLedger::provision(&journal, &floor, scope)?;
        let prior = ledger.journal.checkpoint()?;
        let frame = ContentDigest::of(b"signed frame");
        assert_eq!(
            ledger
                .journal
                .reserve(&header(scope, 0), frame, 20, prior, None, |_| Err(
                    Error::Storage
                ))
                .err(),
            Some(Error::Uncertain),
        );
        let mut next = header(scope, 1);
        next.message_id[0] ^= 1;
        assert_eq!(
            ledger.reserve(&next, frame, 21).err(),
            Some(Error::Uncertain)
        );
        drop(ledger);

        assert_eq!(
            SealedDeliveryLedger::reopen(&journal, &floor, scope).err(),
            Some(Error::Uncertain)
        );
        let ledger = SealedDeliveryLedger::reconcile_interrupted(&journal, &floor, scope)?;
        assert_eq!(
            ledger.reserve(&header(scope, 0), frame, 21).err(),
            Some(Error::Duplicate)
        );
        ledger.reserve(&next, ContentDigest::of(b"next signed frame"), 21)?;
        Ok(())
    }
}
