//! Durable single-flight producer state for one sealed child context.

use std::path::Path;
#[cfg(any(feature = "onion", test))]
use std::sync::Arc;

use harw_protocol::e2ee::child_info::SealedChildInfo;
use harw_protocol::e2ee::receipt::{
    SEALED_CHILD_INFO_RECEIPT_BYTES, SealedChildInfoOutcome, SignedChildInfoReceipt,
};
use harw_protocol::e2ee::{MAX_SEALED_CONTROL_FRAME_BYTES, SealedControlFrame, SealedControlPlane};
use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

use super::{
    ChildInfoAllocation, ChildInfoDestination, SealedDeliveryError as Error, SealedMessageSigner,
    child_info_receipt::verify_child_info_receipt,
    replay::{
        GenesisRecord, JournalRole, PrivateDirectory, SealedQueueStatus,
        initialize_unpublished_pair, separate_paths,
    },
    seal_child_info,
};

pub(super) const STATE: &str = "child-info-outbox-v1.json";
pub(super) const FLOOR: &str = "child-info-outbox-floor-v1.json";
pub(super) const INITIALIZING: &str = "child-info-outbox-initializing-v1.json";
pub(super) const MAX_STATE: u64 =
    4 * (MAX_SEALED_CONTROL_FRAME_BYTES + SEALED_CHILD_INFO_RECEIPT_BYTES) as u64 + 4096;
pub(super) const MAX_FLOOR: u64 = 512;

/// The retained commitment to one exact revision of the sender's outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedChildInfoOutboxCheckpoint {
    pub scope: ContentDigest,
    pub revision: u64,
    pub state: ContentDigest,
}

/// An owner-held checkpoint service explicitly selected by the deployment.
/// Calls are blocking and carry only the commitments for one attempt.
pub trait SealedChildInfoExternalFloor: Send + Sync {
    fn read_checkpoint(&self) -> Result<SealedChildInfoOutboxCheckpoint, Error>;

    fn compare_and_advance(
        &self,
        prior: SealedChildInfoOutboxCheckpoint,
        successor: SealedChildInfoOutboxCheckpoint,
    ) -> Result<(), Error>;
}

/// Owner custody of the sender's rollback checkpoint. It has no access to
/// the sender's journal, credentials or message keys.
pub struct SealedChildInfoOutboxFloor {
    files: PrivateDirectory,
    scope: ContentDigest,
}

impl SealedChildInfoOutboxFloor {
    fn new(files: PrivateDirectory, scope: ContentDigest) -> Self {
        Self { files, scope }
    }

    /// Opens an initialized owner floor without opening the sender journal.
    pub fn reopen(path: &Path, scope: ContentDigest) -> Result<Self, Error> {
        let floor = Self::new(PrivateDirectory::open(path)?, scope);
        floor.checkpoint(|| true)?;
        Ok(floor)
    }

    /// Reads the exact retained revision under the floor lock.
    pub fn checkpoint(
        &self,
        current: impl FnOnce() -> bool,
    ) -> Result<SealedChildInfoOutboxCheckpoint, Error> {
        let _lock = self.files.lock()?;
        if !current() {
            return Err(Error::NotAdmitted);
        }
        self.read_locked()
    }

    /// Advances only from the exact retained commitment to its immediate
    /// successor. An uncertain caller must read back the retained head.
    pub fn compare_and_advance(
        &self,
        prior: SealedChildInfoOutboxCheckpoint,
        successor: SealedChildInfoOutboxCheckpoint,
        current: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        let _lock = self.files.lock()?;
        self.advance_locked(prior, successor, current)
    }

    fn read_locked(&self) -> Result<SealedChildInfoOutboxCheckpoint, Error> {
        if self.files.read_optional(INITIALIZING, MAX_FLOOR)?.is_some() {
            return Err(Error::Uncertain);
        }
        let retained: SealedChildInfoOutboxCheckpoint =
            serde_json::from_slice(&self.files.read(FLOOR, MAX_FLOOR)?)
                .map_err(|_| Error::Storage)?;
        if self.scope.as_bytes() == &[0; 32]
            || self.scope != retained.scope
            || retained.state.as_bytes() == &[0; 32]
        {
            return Err(Error::NotAdmitted);
        }
        self.files.sync()?;
        Ok(retained)
    }

    fn advance_locked(
        &self,
        prior: SealedChildInfoOutboxCheckpoint,
        successor: SealedChildInfoOutboxCheckpoint,
        current: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        if prior.scope != self.scope
            || successor.scope != self.scope
            || successor.state.as_bytes() == &[0; 32]
        {
            return Err(Error::NotAdmitted);
        }
        if prior.revision.checked_add(1) != Some(successor.revision) || self.read_locked()? != prior
        {
            return Err(Error::Conflict);
        }
        if !current() {
            return Err(Error::NotAdmitted);
        }
        self.write_locked(successor)
    }

    fn write_locked(&self, checkpoint: SealedChildInfoOutboxCheckpoint) -> Result<(), Error> {
        let bytes = serde_json::to_vec(&checkpoint).map_err(|_| Error::Storage)?;
        self.files.write(FLOOR, &bytes, MAX_FLOOR)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    scope: ContentDigest,
    revision: u64,
    predecessor: Option<SealedChildInfoOutboxCheckpoint>,
    next_sequence: u64,
    pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_receipt: Option<Vec<u8>>,
    /// Absent in the genesis record and in journals that staged their first
    /// frame before these totals existed. Absent means unknown, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activity: Option<Activity>,
}

/// Totals since the first staged frame.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    /// Submissions proven unsent, so the frame became ready again.
    retries: u64,
    /// Signed terminal receipts that reported a rejection.
    refusals: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    ciphertext: Vec<u8>,
    may_have_sent: bool,
    /// Retained in the authenticated outbox checkpoint. The transport's
    /// random message ID is independent of the encrypted domain operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery: Option<ContentDigest>,
}

/// Check the exact retained revision or its sole interrupted successor.
/// An offline storage upgrade cannot advance a floor or resolve a receipt.
pub(super) fn check_upgrade(
    bytes: &[u8],
    floor: &[u8],
    scope: ContentDigest,
) -> Result<u64, Error> {
    let head: SealedChildInfoOutboxCheckpoint =
        serde_json::from_slice(floor).map_err(|_| Error::Storage)?;
    let state: State = serde_json::from_slice(bytes).map_err(|_| Error::Storage)?;
    state.check(scope)?;
    if head.scope != scope
        || head.state.as_bytes() == &[0; 32]
        || state.checkpoint(bytes) != head && state.predecessor != Some(head)
    {
        return Err(Error::Conflict);
    }
    Ok(head.revision)
}

/// Whether one immutable frame is ready or requires a recipient receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedChildInfoOutboxStatus {
    Empty,
    Ready,
    Uncertain,
}

#[cfg(feature = "onion")]
pub(crate) struct VerifiedTerminalReceipt {
    wire: bytes::Bytes,
    frame: ContentDigest,
    outcome: SealedChildInfoOutcome,
    checked_at_ms: u64,
    valid_until_ms: u64,
}

#[cfg(feature = "onion")]
impl VerifiedTerminalReceipt {
    pub(crate) fn new(
        wire: bytes::Bytes,
        pending: &[u8],
        destination: &ChildInfoDestination<'_>,
        now_ms: u64,
    ) -> Result<Self, Error> {
        let outcome = verify_child_info_receipt(&wire, pending, destination, now_ms)
            .map_err(|_| Error::NotAdmitted)?;
        Ok(Self {
            wire,
            frame: ContentDigest::of(pending),
            outcome,
            checked_at_ms: now_ms,
            valid_until_ms: destination.recipient.valid_until_ms,
        })
    }
}

/// One private outbox and a separately retained rollback checkpoint.
pub struct SealedChildInfoOutbox {
    journal: PrivateDirectory,
    floor: OutboxFloor,
    scope: ContentDigest,
}

enum OutboxFloor {
    Local(SealedChildInfoOutboxFloor),
    External(Box<dyn SealedChildInfoExternalFloor>),
}

impl OutboxFloor {
    fn lock(&self) -> Result<Option<std::fs::File>, Error> {
        match self {
            Self::Local(floor) => floor.files.lock().map(Some),
            Self::External(_) => Ok(None),
        }
    }

    fn read_locked(&self) -> Result<SealedChildInfoOutboxCheckpoint, Error> {
        match self {
            Self::Local(floor) => floor.read_locked(),
            Self::External(floor) => floor.read_checkpoint(),
        }
    }

    fn advance_locked(
        &self,
        prior: SealedChildInfoOutboxCheckpoint,
        next: SealedChildInfoOutboxCheckpoint,
    ) -> Result<(), Error> {
        match self {
            Self::Local(floor) => floor.advance_locked(prior, next, || true),
            Self::External(floor) => floor.compare_and_advance(prior, next),
        }
    }
}

impl SealedChildInfoOutbox {
    /// Explicit provisioning for a fresh context. Existing state stays intact.
    pub fn provision(journal: &Path, floor: &Path, scope: ContentDigest) -> Result<Self, Error> {
        if scope.as_bytes() == &[0; 32] {
            return Err(Error::NotAdmitted);
        }
        let (journal_path, floor_path) = separate_paths(journal, floor)?;
        let (journal, journal_parent) = PrivateDirectory::create(&journal_path)?;
        let (floor, floor_parent) = PrivateDirectory::create(&floor_path)?;
        let floor = SealedChildInfoOutboxFloor::new(floor, scope);
        let _floor = floor.files.lock()?;
        let _journal = journal.lock()?;
        let journal = journal.protected(JournalRole::Sender, scope, true)?;
        let head = write_state(&journal, &State::genesis(scope), scope)?;
        floor.write_locked(head).map_err(|_| Error::Uncertain)?;
        journal_parent.sync_all().map_err(|_| Error::Uncertain)?;
        floor_parent.sync_all().map_err(|_| Error::Uncertain)?;
        Ok(Self {
            journal,
            floor: OutboxFloor::Local(floor),
            scope,
        })
    }

    /// Finish first-use provisioning under the owner's unpublished grant
    /// reservation. An existing journal can only be repaired while the
    /// independent floor retains the exact initialization intent.
    pub fn initialize_unpublished(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
    ) -> Result<Self, Error> {
        if scope.as_bytes() == &[0; 32] {
            return Err(Error::NotAdmitted);
        }
        let (journal_path, floor_path) = separate_paths(journal, floor)?;
        let genesis = State::genesis(scope);
        let state = serde_json::to_vec(&genesis).map_err(|_| Error::Storage)?;
        let checkpoint =
            serde_json::to_vec(&genesis.checkpoint(&state)).map_err(|_| Error::Storage)?;
        let (journal, floor) = initialize_unpublished_pair(
            &journal_path,
            &floor_path,
            scope,
            JournalRole::Sender,
            INITIALIZING,
            GenesisRecord {
                name: STATE,
                bytes: &state,
                limit: MAX_STATE,
            },
            GenesisRecord {
                name: FLOOR,
                bytes: &checkpoint,
                limit: MAX_FLOOR,
            },
        )?;
        Ok(Self {
            journal,
            floor: OutboxFloor::Local(SealedChildInfoOutboxFloor::new(floor, scope)),
            scope,
        })
    }

    /// Mount retained state, without creating or replacing reservations.
    pub fn reopen(journal: &Path, floor: &Path, scope: ContentDigest) -> Result<Self, Error> {
        Self::mount(journal, floor, scope, false)
    }

    /// Recover the one successor written before an interrupted floor update.
    /// A frame marked as possibly sent still requires recipient evidence.
    pub fn reconcile_interrupted(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
    ) -> Result<Self, Error> {
        Self::mount(journal, floor, scope, true)
    }

    /// Mount an already provisioned worker journal against the explicit
    /// owner checkpoint. Recover only the exact independently retained
    /// predecessor of a durable local successor. No floor path is opened.
    pub fn reconcile_with_external_floor(
        journal: &Path,
        scope: ContentDigest,
        floor: Box<dyn SealedChildInfoExternalFloor>,
    ) -> Result<Self, Error> {
        Self {
            journal: PrivateDirectory::open(journal)?.protected(
                JournalRole::Sender,
                scope,
                false,
            )?,
            floor: OutboxFloor::External(floor),
            scope,
        }
        .validate_mount(true)
    }

    fn mount(
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
        reconcile: bool,
    ) -> Result<Self, Error> {
        let (journal, floor) = separate_paths(journal, floor)?;
        let journal =
            PrivateDirectory::open(&journal)?.protected(JournalRole::Sender, scope, false)?;
        let floor = SealedChildInfoOutboxFloor::new(PrivateDirectory::open(&floor)?, scope);
        journal.require_distinct(&floor.files)?;
        Self {
            journal,
            floor: OutboxFloor::Local(floor),
            scope,
        }
        .validate_mount(reconcile)
    }

    fn validate_mount(self, reconcile: bool) -> Result<Self, Error> {
        {
            let _floor = self.floor.lock()?;
            let _journal = self.journal.lock()?;
            let (state, head, retained) = self.read_state()?;
            if head != retained {
                if !reconcile || state.predecessor != Some(retained) {
                    return Err(Error::Uncertain);
                }
                self.journal.sync()?;
                self.floor.advance_locked(retained, head)?;
            }
        }
        Ok(self)
    }

    /// Allocate the next sequence under the writer lock and persist only the
    /// signed ciphertext. A pending frame survives restart unchanged.
    pub fn stage(
        &self,
        destination: &ChildInfoDestination<'_>,
        signer: &SealedMessageSigner,
        info: &SealedChildInfo<'_>,
        message_id: [u8; 16],
        issued_at_ms: u64,
        expires_at_ms: u64,
    ) -> Result<(), Error> {
        if destination.context.commitment().ok() != Some(self.scope) {
            return Err(Error::NotAdmitted);
        }
        self.update(|state| {
            if state.pending.is_some() {
                return Err(Error::Conflict);
            }
            if state.next_sequence == u64::MAX {
                return Err(Error::Capacity);
            }
            let allocation = ChildInfoAllocation {
                message_id,
                sequence: state.next_sequence,
                issued_at_ms,
                expires_at_ms,
            };
            let message = seal_child_info(destination, allocation, signer, info, issued_at_ms)
                .map_err(|_| Error::NotAdmitted)?;
            let item = info
                .delivery_id(destination.child, destination.parent)
                .map_err(|_| Error::NotAdmitted)?;
            state.pending = Some(Pending {
                ciphertext: message.ciphertext().to_vec(),
                may_have_sent: false,
                delivery: Some(ContentDigest::of(item.as_str().as_bytes())),
            });
            if state.revision == 0 {
                state.activity = Some(Activity::default());
            }
            Ok(())
        })
    }

    pub fn status(&self) -> Result<SealedChildInfoOutboxStatus, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let (state, _) = self.current()?;
        Ok(state.status())
    }

    /// Numbers for the operator. Nothing is changed and an uncertain frame
    /// stays uncertain.
    pub fn queue_status(&self, now_ms: u64) -> Result<SealedQueueStatus, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        self.current()?.0.queue_status(now_ms)
    }

    /// Whether this scope has ever staged a frame. Its authenticated
    /// checkpoint keeps the distinction even after a slot is retired.
    pub fn has_staged_history(&self) -> Result<bool, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let (state, _) = self.current()?;
        Ok(state.revision != 0)
    }

    /// Identify the previously staged operation only when the retained slot
    /// still proves no submission could have reached its destination.
    #[cfg(any(feature = "onion", test))]
    pub fn ready_message_id(&self) -> Result<[u8; 16], Error> {
        let wire = self.ready_frame()?;
        SealedControlFrame::decode(&wire)
            .map(|frame| frame.header().message_id)
            .map_err(|_| Error::Storage)
    }

    /// Resolve a submission ID under the retained floor. Prior Worker slots
    /// used their context-derived operation ID in the signed header. Permit
    /// that comparison only on legacy frames lacking a delivery commitment.
    #[cfg(any(feature = "onion", test))]
    pub fn ready_message_for(
        &self,
        expected: &ItemId,
        legacy_worker_id: Option<[u8; 16]>,
    ) -> Result<[u8; 16], Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let pending = self.current()?.0.pending.ok_or(Error::NotAdmitted)?;
        if pending.may_have_sent {
            return Err(Error::Uncertain);
        }
        let id = pending.frame()?.header().message_id;
        match pending.delivery {
            Some(delivery) if delivery == ContentDigest::of(expected.as_str().as_bytes()) => Ok(id),
            None if legacy_worker_id == Some(id) => Ok(id),
            _ => Err(Error::NotAdmitted),
        }
    }

    /// Drop an expired slot only when the persisted state still proves that
    /// it could not have been submitted. Return the resulting slot status.
    pub fn status_after_unsent_expiry(
        &self,
        now_ms: u64,
    ) -> Result<SealedChildInfoOutboxStatus, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let (mut state, head) = self.current()?;
        if state.unsent_expired(now_ms)? {
            state.pending = None;
            self.commit_successor(state, head)?;
            return Ok(SealedChildInfoOutboxStatus::Empty);
        }
        Ok(state.status())
    }

    /// Release a never-submitted frame after its deadline. Its sequence still
    /// belongs to the sender because no request could have reached the peer.
    pub fn discard_expired_unsent(&self, now_ms: u64) -> Result<(), Error> {
        self.update(|state| {
            if !state.unsent_expired(now_ms)? {
                return Err(Error::NotAdmitted);
            }
            state.pending = None;
            Ok(())
        })
    }

    /// Resolve an uncertain submission using signed terminal evidence.
    /// Persist the exact receipt and advance the sequence in one transition.
    pub fn reconcile_terminal_receipt(
        &self,
        receipt: &[u8],
        destination: &ChildInfoDestination<'_>,
        now_ms: u64,
        current_grant: impl FnOnce() -> bool,
    ) -> Result<SealedChildInfoOutcome, Error> {
        if receipt.len() != SEALED_CHILD_INFO_RECEIPT_BYTES {
            return Err(Error::NotAdmitted);
        }
        self.update(|state| {
            let pending = state
                .pending
                .as_ref()
                .filter(|pending| pending.may_have_sent)
                .ok_or(Error::NotAdmitted)?;
            let outcome =
                verify_child_info_receipt(receipt, &pending.ciphertext, destination, now_ms)
                    .map_err(|_| Error::NotAdmitted)?;
            if !current_grant() {
                return Err(Error::NotAdmitted);
            }
            state.finish_receipt(receipt, outcome)?;
            Ok(outcome)
        })
    }

    #[cfg(feature = "onion")]
    pub(crate) fn reconcile_verified_receipt(
        &self,
        receipt: VerifiedTerminalReceipt,
        current_grant: impl FnOnce() -> Option<u64>,
    ) -> Result<SealedChildInfoOutcome, Error> {
        self.update(|state| {
            let pending = state
                .pending
                .as_ref()
                .filter(|pending| pending.may_have_sent)
                .ok_or(Error::NotAdmitted)?;
            if ContentDigest::of(&pending.ciphertext) != receipt.frame
                || !current_grant().is_some_and(|time| {
                    (receipt.checked_at_ms..receipt.valid_until_ms).contains(&time)
                })
            {
                return Err(Error::NotAdmitted);
            }
            state.finish_receipt(&receipt.wire, receipt.outcome)?;
            Ok(receipt.outcome)
        })
    }

    /// Return the signed receipt retained by the last reconciliation.
    pub fn last_reconciled_receipt(&self) -> Result<Option<Vec<u8>>, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        Ok(self.current()?.0.last_receipt)
    }

    #[cfg(any(feature = "onion", test))]
    pub(crate) fn ready_frame(&self) -> Result<bytes::Bytes, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let (state, _) = self.current()?;
        let pending = state.pending.ok_or(Error::NotAdmitted)?;
        if pending.may_have_sent {
            return Err(Error::Uncertain);
        }
        Ok(bytes::Bytes::from(pending.ciphertext))
    }

    #[cfg(feature = "onion")]
    pub(crate) fn unresolved_frame(&self) -> Result<bytes::Bytes, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let (state, _) = self.current()?;
        state
            .pending
            .filter(|pending| pending.may_have_sent)
            .map(|pending| bytes::Bytes::from(pending.ciphertext))
            .ok_or(Error::NotAdmitted)
    }

    #[cfg(any(feature = "onion", test))]
    pub(crate) fn begin(self: &Arc<Self>, frame: ContentDigest) -> Result<Submission, Error> {
        self.update(|state| {
            let pending = state.pending.as_mut().ok_or(Error::NotAdmitted)?;
            if pending.may_have_sent || ContentDigest::of(&pending.ciphertext) != frame {
                return Err(Error::Conflict);
            }
            pending.may_have_sent = true;
            Ok(())
        })?;
        Ok(Submission {
            outbox: Arc::clone(self),
            frame,
        })
    }

    fn update<T>(&self, change: impl FnOnce(&mut State) -> Result<T, Error>) -> Result<T, Error> {
        let _floor = self.floor.lock()?;
        let _journal = self.journal.lock()?;
        let (mut state, head) = self.current()?;
        let result = change(&mut state)?;
        self.commit_successor(state, head)?;
        Ok(result)
    }

    fn commit_successor(
        &self,
        mut state: State,
        head: SealedChildInfoOutboxCheckpoint,
    ) -> Result<(), Error> {
        state.revision = head.revision.checked_add(1).ok_or(Error::Capacity)?;
        state.predecessor = Some(head);
        let next = write_state(&self.journal, &state, self.scope)?;
        self.floor
            .advance_locked(head, next)
            .map_err(|_| Error::Uncertain)
    }

    fn current(&self) -> Result<(State, SealedChildInfoOutboxCheckpoint), Error> {
        let (state, head, retained) = self.read_state()?;
        if head != retained {
            return Err(Error::Uncertain);
        }
        Ok((state, head))
    }

    fn read_state(
        &self,
    ) -> Result<
        (
            State,
            SealedChildInfoOutboxCheckpoint,
            SealedChildInfoOutboxCheckpoint,
        ),
        Error,
    > {
        let retained = self.floor.read_locked()?;
        if self.scope.as_bytes() == &[0; 32]
            || retained.scope != self.scope
            || retained.state.as_bytes() == &[0; 32]
        {
            return Err(Error::NotAdmitted);
        }
        let bytes = self.journal.read(STATE, MAX_STATE)?;
        let state: State = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
        state.check(self.scope)?;
        let head = state.checkpoint(&bytes);
        Ok((state, head, retained))
    }
}

fn write_state(
    journal: &PrivateDirectory,
    state: &State,
    scope: ContentDigest,
) -> Result<SealedChildInfoOutboxCheckpoint, Error> {
    state.check(scope)?;
    let bytes = serde_json::to_vec(state).map_err(|_| Error::Storage)?;
    journal.write(STATE, &bytes, MAX_STATE)?;
    Ok(state.checkpoint(&bytes))
}

impl State {
    fn genesis(scope: ContentDigest) -> Self {
        Self {
            scope,
            revision: 0,
            predecessor: None,
            next_sequence: 0,
            pending: None,
            last_receipt: None,
            activity: None,
        }
    }

    fn status(&self) -> SealedChildInfoOutboxStatus {
        match &self.pending {
            None => SealedChildInfoOutboxStatus::Empty,
            Some(pending) if pending.may_have_sent => SealedChildInfoOutboxStatus::Uncertain,
            Some(_) => SealedChildInfoOutboxStatus::Ready,
        }
    }

    fn queue_status(&self, now_ms: u64) -> Result<SealedQueueStatus, Error> {
        let mut status = SealedQueueStatus {
            queued_messages: 0,
            queued_bytes: Some(0),
            oldest_expires_at_ms: None,
            delivery_lag_ms: None,
            receipt_lag_ms: None,
            uncertain: 0,
            expired: 0,
            retries: self.activity.as_ref().map(|activity| activity.retries),
            refusals: self.activity.as_ref().map(|activity| activity.refusals),
        };
        let Some(pending) = &self.pending else {
            return Ok(status);
        };
        let frame = pending.frame()?;
        let header = frame.header();
        let lag = Some(now_ms.saturating_sub(header.issued_at_ms));
        status.queued_messages = 1;
        status.queued_bytes = u64::try_from(pending.ciphertext.len()).ok();
        status.oldest_expires_at_ms = Some(header.expires_at_ms);
        status.expired = u64::from(now_ms >= header.expires_at_ms);
        if pending.may_have_sent {
            status.uncertain = 1;
            status.receipt_lag_ms = lag;
        } else {
            status.delivery_lag_ms = lag;
        }
        Ok(status)
    }

    fn unsent_expired(&self, now_ms: u64) -> Result<bool, Error> {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|pending| !pending.may_have_sent)
        else {
            return Ok(false);
        };
        Ok(now_ms >= pending.frame()?.header().expires_at_ms)
    }

    fn finish_receipt(
        &mut self,
        receipt: &[u8],
        outcome: SealedChildInfoOutcome,
    ) -> Result<(), Error> {
        self.next_sequence = self.next_sequence.checked_add(1).ok_or(Error::Capacity)?;
        self.pending = None;
        self.last_receipt = Some(receipt.to_vec());
        if outcome == SealedChildInfoOutcome::RejectedAfterReservation
            && let Some(activity) = &mut self.activity
        {
            activity.refusals = activity.refusals.saturating_add(1);
        }
        Ok(())
    }

    fn check(&self, scope: ContentDigest) -> Result<(), Error> {
        let predecessor_valid = match self.predecessor {
            None => {
                self.revision == 0
                    && self.next_sequence == 0
                    && self.pending.is_none()
                    && self.last_receipt.is_none()
                    && self.activity.is_none()
            }
            Some(prior) => {
                prior.scope == scope && prior.revision.checked_add(1) == Some(self.revision)
            }
        };
        if self.scope != scope || !predecessor_valid {
            return Err(Error::Storage);
        }
        if let Some(pending) = &self.pending {
            let frame = pending.frame()?;
            let header = frame.header();
            if header.plane != SealedControlPlane::AgentInternal
                || &header.context_commitment != scope.as_bytes()
                || header.sequence != self.next_sequence
            {
                return Err(Error::Storage);
            }
        }
        if let Some(bytes) = &self.last_receipt {
            let receipt = SignedChildInfoReceipt::decode(bytes)
                .map_err(|_| Error::Storage)?
                .receipt;
            if &receipt.context != scope.as_bytes() || receipt.sequence >= self.next_sequence {
                return Err(Error::Storage);
            }
        }
        Ok(())
    }

    fn checkpoint(&self, bytes: &[u8]) -> SealedChildInfoOutboxCheckpoint {
        SealedChildInfoOutboxCheckpoint {
            scope: self.scope,
            revision: self.revision,
            state: ContentDigest::of(bytes),
        }
    }
}

#[cfg(test)]
mod initialization_tests {
    use super::*;

    struct OwnerFloor(Arc<SealedChildInfoOutboxFloor>);

    impl SealedChildInfoExternalFloor for OwnerFloor {
        fn read_checkpoint(&self) -> Result<SealedChildInfoOutboxCheckpoint, Error> {
            self.0.checkpoint(|| true)
        }

        fn compare_and_advance(
            &self,
            prior: SealedChildInfoOutboxCheckpoint,
            successor: SealedChildInfoOutboxCheckpoint,
        ) -> Result<(), Error> {
            self.0.compare_and_advance(prior, successor, || true)
        }
    }

    #[test]
    fn external_floor_recovers_only_the_retained_predecessor_and_drives_later_commits()
    -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let root = temporary
            .path()
            .canonicalize()
            .map_err(|_| Error::Storage)?;
        let journal = root.join("worker-journal");
        let floor = root.join("separate-owner-floor");
        let scope = ContentDigest::of(b"external checkpoint");
        let local = SealedChildInfoOutbox::provision(&journal, &floor, scope)?;
        let owner = Arc::new(SealedChildInfoOutboxFloor::reopen(&floor, scope)?);
        let prior = owner.checkpoint(|| true)?;
        let successor = {
            let _lock = local.journal.lock()?;
            let mut state = State::genesis(scope);
            state.revision = prior.revision + 1;
            state.predecessor = Some(prior);
            write_state(&local.journal, &state, scope)?
        };
        assert_eq!(owner.checkpoint(|| true)?, prior);

        let remote = SealedChildInfoOutbox::reconcile_with_external_floor(
            &journal,
            scope,
            Box::new(OwnerFloor(Arc::clone(&owner))),
        )?;
        assert_eq!(owner.checkpoint(|| true)?, successor);
        remote.update(|state| {
            state.next_sequence += 1;
            Ok(())
        })?;
        let advanced = owner.checkpoint(|| true)?;
        assert_eq!(advanced.revision, successor.revision + 1);
        assert_ne!(advanced.state, successor.state);

        {
            let _lock = remote.journal.lock()?;
            write_state(&remote.journal, &State::genesis(scope), scope)?;
        }
        assert!(
            SealedChildInfoOutbox::reconcile_with_external_floor(
                &journal,
                scope,
                Box::new(OwnerFloor(Arc::clone(&owner))),
            )
            .is_err()
        );
        assert_eq!(owner.checkpoint(|| true)?, advanced);
        Ok(())
    }

    #[test]
    fn owner_checkpoint_refuses_forks_stale_heads_and_a_retired_grant() -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let root = temporary
            .path()
            .canonicalize()
            .map_err(|_| Error::Storage)?;
        let journal = root.join("journal");
        let floor_path = root.join("owner-floor");
        let scope = ContentDigest::of(b"worker attempt");
        let outbox = SealedChildInfoOutbox::provision(&journal, &floor_path, scope)?;
        let floor = SealedChildInfoOutboxFloor::reopen(&floor_path, scope)?;
        let prior = floor.checkpoint(|| true)?;
        let next = SealedChildInfoOutboxCheckpoint {
            scope,
            revision: prior.revision + 1,
            state: ContentDigest::of(b"journal successor"),
        };
        let fork = SealedChildInfoOutboxCheckpoint {
            state: ContentDigest::of(b"forged predecessor"),
            ..prior
        };
        assert_eq!(
            floor.compare_and_advance(fork, next, || true),
            Err(Error::Conflict)
        );
        assert_eq!(
            floor.compare_and_advance(prior, next, || false),
            Err(Error::NotAdmitted)
        );
        assert_eq!(floor.checkpoint(|| true)?, prior);

        floor.compare_and_advance(prior, next, || true)?;
        assert_eq!(floor.checkpoint(|| true)?, next);
        assert_eq!(
            floor.compare_and_advance(prior, next, || true),
            Err(Error::Conflict)
        );
        assert_eq!(outbox.status(), Err(Error::Uncertain));
        Ok(())
    }

    #[test]
    fn interrupted_genesis_resumes_only_with_the_retained_intent() -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let journal_path = temporary.path().join("journal");
        let floor_path = temporary.path().join("floor");
        let scope = ContentDigest::of(b"initial child context");
        let (floor, _) = PrivateDirectory::create(&floor_path)?;
        let genesis = State::genesis(scope);
        let state = serde_json::to_vec(&genesis).map_err(|_| Error::Storage)?;
        let checkpoint =
            serde_json::to_vec(&genesis.checkpoint(&state)).map_err(|_| Error::Storage)?;
        floor.write(INITIALIZING, &checkpoint, MAX_FLOOR)?;
        floor.write(FLOOR, &checkpoint, MAX_FLOOR)?;
        let (journal, _) = PrivateDirectory::create(&journal_path)?;
        assert!(SealedChildInfoOutbox::reopen(&journal_path, &floor_path, scope).is_err());
        assert!(
            SealedChildInfoOutbox::initialize_unpublished(
                &journal_path,
                &floor_path,
                ContentDigest::of(b"other context"),
            )
            .is_err()
        );

        let outbox =
            SealedChildInfoOutbox::initialize_unpublished(&journal_path, &floor_path, scope)?;
        assert_eq!(outbox.status()?, SealedChildInfoOutboxStatus::Empty);
        assert!(floor.read_optional(INITIALIZING, MAX_FLOOR)?.is_none());
        journal.remove(STATE)?;
        assert!(
            SealedChildInfoOutbox::initialize_unpublished(&journal_path, &floor_path, scope,)
                .is_err()
        );
        assert!(journal.read_optional(STATE, MAX_STATE)?.is_none());
        Ok(())
    }

    #[test]
    fn genesis_initialization_refuses_an_advanced_floor() -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let journal = temporary.path().join("journal");
        let floor = temporary.path().join("floor");
        let scope = ContentDigest::of(b"advanced child context");
        let outbox = SealedChildInfoOutbox::initialize_unpublished(&journal, &floor, scope)?;
        outbox.update(|_| Ok(()))?;
        assert!(SealedChildInfoOutbox::initialize_unpublished(&journal, &floor, scope).is_err());
        assert!(SealedChildInfoOutbox::reopen(&journal, &floor, scope).is_ok());
        Ok(())
    }

    fn pending(scope: ContentDigest) -> Result<Pending, Error> {
        use harw_protocol::e2ee::{SEALED_CONTROL_SIGNATURE_BYTES, SealedControlHeader};

        let header = SealedControlHeader {
            plane: SealedControlPlane::AgentInternal,
            context_commitment: *scope.as_bytes(),
            sender_credential: [1; 32],
            recipient_credential: [2; 32],
            message_id: [3; 16],
            sequence: 0,
            issued_at_ms: 10,
            expires_at_ms: 100,
            envelope_len: 1,
        };
        Ok(Pending {
            ciphertext: SealedControlFrame::encode(
                &header,
                b"c",
                &[1; SEALED_CONTROL_SIGNATURE_BYTES],
            )
            .map_err(|_| Error::Storage)?,
            may_have_sent: false,
            delivery: None,
        })
    }

    #[test]
    fn genesis_bytes_stay_those_of_earlier_versions() -> Result<(), Error> {
        let scope = ContentDigest::of(b"genesis bytes");
        let bytes = serde_json::to_vec(&State::genesis(scope)).map_err(|_| Error::Storage)?;
        let expected = format!(
            "{{\"scope\":\"{scope}\",\"revision\":0,\"predecessor\":null,\
             \"next_sequence\":0,\"pending\":null}}"
        );
        assert_eq!(bytes, expected.as_bytes());
        // Totals belong to a staged history, never to the genesis record.
        let mut state = State::genesis(scope);
        state.activity = Some(Activity::default());
        assert_eq!(state.check(scope), Err(Error::Storage));
        Ok(())
    }

    #[test]
    fn queue_numbers_follow_the_retained_frame() -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let journal = temporary.path().join("journal");
        let floor = temporary.path().join("floor");
        let scope = ContentDigest::of(b"queue numbers");
        let outbox = Arc::new(SealedChildInfoOutbox::provision(&journal, &floor, scope)?);
        let empty = outbox.queue_status(50)?;
        assert_eq!((empty.queued_messages, empty.queued_bytes), (0, Some(0)));
        assert_eq!((empty.retries, empty.refusals), (None, None));

        let frame = pending(scope)?;
        let length = u64::try_from(frame.ciphertext.len()).map_err(|_| Error::Storage)?;
        let digest = ContentDigest::of(&frame.ciphertext);
        outbox.update(|state| {
            state.pending = Some(frame);
            state.activity = Some(Activity::default());
            Ok(())
        })?;
        let ready = SealedQueueStatus {
            queued_messages: 1,
            queued_bytes: Some(length),
            oldest_expires_at_ms: Some(100),
            delivery_lag_ms: Some(40),
            receipt_lag_ms: None,
            uncertain: 0,
            expired: 0,
            retries: Some(0),
            refusals: Some(0),
        };
        assert_eq!(outbox.queue_status(50)?, ready);
        // A clock behind the frame shows no lag instead of failing.
        assert_eq!(outbox.queue_status(5)?.delivery_lag_ms, Some(0));

        let submission = outbox.begin(digest)?;
        let uncertain = outbox.queue_status(100)?;
        assert_eq!((uncertain.uncertain, uncertain.expired), (1, 1));
        assert_eq!(uncertain.delivery_lag_ms, None);
        assert_eq!(uncertain.receipt_lag_ms, Some(90));
        assert_eq!(outbox.status()?, SealedChildInfoOutboxStatus::Uncertain);
        submission.before_send()?;
        assert_eq!(outbox.queue_status(50)?.retries, Some(1));
        outbox.update(|state| {
            state.finish_receipt(&[], SealedChildInfoOutcome::RejectedAfterReservation)?;
            // This fixture has no signed receipt to retain.
            state.last_receipt = None;
            Ok(())
        })?;
        let refused = outbox.queue_status(50)?;
        assert_eq!((refused.queued_messages, refused.refusals), (0, Some(1)));
        Ok(())
    }

    #[test]
    fn a_journal_without_totals_stays_unknown() -> Result<(), Error> {
        let temporary = tempfile::tempdir().map_err(|_| Error::Storage)?;
        let journal = temporary.path().join("journal");
        let floor = temporary.path().join("floor");
        let scope = ContentDigest::of(b"earlier journal");
        let outbox = Arc::new(SealedChildInfoOutbox::provision(&journal, &floor, scope)?);
        let frame = pending(scope)?;
        let digest = ContentDigest::of(&frame.ciphertext);
        outbox.update(|state| {
            state.pending = Some(frame);
            Ok(())
        })?;
        outbox.begin(digest)?.before_send()?;
        let status = outbox.queue_status(50)?;
        assert_eq!((status.retries, status.refusals), (None, None));
        let bytes = outbox.journal.read(STATE, MAX_STATE)?;
        assert!(!String::from_utf8_lossy(&bytes).contains("activity"));
        Ok(())
    }
}

impl Pending {
    fn frame(&self) -> Result<SealedControlFrame<'_>, Error> {
        SealedControlFrame::decode(&self.ciphertext).map_err(|_| Error::Storage)
    }
}

/// Dropping an in-flight submission leaves the outbox in an uncertain state.
#[cfg(any(feature = "onion", test))]
pub(crate) struct Submission {
    outbox: Arc<SealedChildInfoOutbox>,
    frame: ContentDigest,
}

/// A broker has no authority to acknowledge delivery on the recipient's behalf.
#[cfg(any(feature = "onion", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PostAcknowledgement {
    InboxAccepted,
    BrokerCustody,
}

#[cfg(any(feature = "onion", test))]
impl Submission {
    pub(crate) fn acknowledge_if(
        self,
        acknowledgement: PostAcknowledgement,
        current: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        match acknowledgement {
            PostAcknowledgement::InboxAccepted => self.finish(true, current),
            PostAcknowledgement::BrokerCustody => {
                // begin() already persisted the exact frame as receipt-only.
                // Keep both the sequence and the journal revision unchanged.
                let _floor = self.outbox.floor.lock()?;
                let _journal = self.outbox.journal.lock()?;
                let (state, _) = self.outbox.current()?;
                let pending = state.pending.ok_or(Error::Conflict)?;
                if !pending.may_have_sent || ContentDigest::of(&pending.ciphertext) != self.frame {
                    return Err(Error::Conflict);
                }
                current().then_some(()).ok_or(Error::Uncertain)
            }
        }
    }

    pub(crate) fn before_send(self) -> Result<(), Error> {
        self.finish(false, || true)
    }

    fn finish(self, accepted: bool, current: impl FnOnce() -> bool) -> Result<(), Error> {
        self.outbox.update(|state| {
            let pending = state.pending.as_mut().ok_or(Error::Conflict)?;
            if !pending.may_have_sent || ContentDigest::of(&pending.ciphertext) != self.frame {
                return Err(Error::Conflict);
            }
            if accepted {
                if !current() {
                    return Err(Error::Uncertain);
                }
                state.next_sequence = state.next_sequence.checked_add(1).ok_or(Error::Capacity)?;
                state.pending = None;
            } else {
                pending.may_have_sent = false;
                if let Some(activity) = &mut state.activity {
                    activity.retries = activity.retries.saturating_add(1);
                }
            }
            Ok(())
        })
    }
}
