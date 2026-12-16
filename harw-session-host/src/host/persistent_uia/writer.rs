//! An exclusive personal transcript writer with ordered per-append authority.

mod activity;
mod work_driver_activity;
pub use work_driver_activity::{AssistantWorkDriverOrigin, AssistantWorkDriverStatusProvider};
mod delivery;
mod history;
mod receipt;
pub use receipt::{AssistantSubmitStatus, canonical_persistent_uia_user_message_id};
pub use receipt::{
    CompletedPersonalUiaReceipt, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
};
pub use delivery::{AssistantDeliveryGuard, AssistantDeliveryScope};
pub use activity::AssistantJobStatusProvider;
mod submit_horizon;
pub use submit_horizon::AssistantSubmitHorizon;
pub use history::{
    AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryPage,
    AssistantHistoryPartCursor, AssistantHistoryPartPage, AssistantHistoryRequest,
    AssistantHistoryRole, MAX_ASSISTANT_HISTORY_MESSAGES,
};

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    sync::{Arc, Mutex, Weak, atomic::Ordering},
};

use harw_fsutil::{ensure_owned_directory, open_dir_nofollow};
use harw_protocol::{
    Cursor,
    items::{ContentPart, TurnItem},
    uia::{AssistantCapability, AssistantInstanceRef, DefinitionRef},
};
use harw_session_store::{
    HolderKind, RecordKind, SessionLease, SessionStoreError, TranscriptReader, TranscriptRecord,
    TranscriptStore,
};
use harw_types::{SessionId, ThreadRef};
use jiff::Timestamp;

use super::{AssistantAdmission, HostConnection, MountedAssistantAuthority, SessionHost, unavailable};
use crate::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute},
};

/// A trusted listener orders one synchronous effect with connection,
/// publication and listener retirement. A liveness callback is insufficient.
pub type AssistantSendGate =
    Arc<dyn Fn(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError> + Send + Sync>;

/// The runtime's configured target. The host checks it against its catalog.
/// No client-provided path, identity or transcript store is accepted.
pub struct AssistantTurnTarget {
    pub instance: AssistantInstanceRef,
    pub canonical_session: SessionId,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub model_route: PersonalUiaModelRoute,
    pub expected_head: Cursor,
}

enum WriterHorizon {
    ExpectedHead,
    VerifiedSnapshot(Option<TranscriptReader>),
}

pub(super) struct WriterMount {
    catalog: Arc<PersonalUiaCatalog>,
    transcripts: Arc<TranscriptStore>,
    directory: File,
    isolation: Option<crate::host::profile_journals::SeparateJournal>,
    claimed: Mutex<HashMap<SessionId, Weak<()>>>,
}

pub(super) enum WriterMounts {
    Legacy(Arc<WriterMount>),
    Exact(HashMap<AssistantInstanceRef, Arc<WriterMount>>),
}

impl MountedAssistantAuthority {
    pub(super) fn writer_for(&self, instance: &AssistantInstanceRef) -> Option<&Arc<WriterMount>> {
        match self.writer.get()? {
            WriterMounts::Legacy(mount) => Some(mount),
            WriterMounts::Exact(mounts) => mounts.get(instance),
        }
    }
}

impl WriterMount {
    fn new(
        catalog: Arc<PersonalUiaCatalog>,
        transcripts: Arc<TranscriptStore>,
    ) -> Result<Self, HostError> {
        let directory = File::from(open_dir_nofollow(transcripts.root())?);
        ensure_owned_directory(&directory)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            return Err(unavailable());
        }
        Ok(Self {
            catalog,
            transcripts,
            directory,
            isolation: None,
            claimed: Mutex::new(HashMap::new()),
        })
    }
}

type TurnRestriction = Arc<dyn Fn() -> bool + Send + Sync>;

/// Exclusive writer for one admitted turn. Call blocking operations on the
/// composition's blocking executor. Never hold an authority gate around
/// model calls. Losing this handle releases the writer, including on error.
pub struct AssistantTurnWriter {
    connection: Arc<HostConnection>,
    admission: AssistantAdmission,
    target: AssistantTurnTarget,
    mount: Arc<WriterMount>,
    head: Mutex<Option<u64>>,
    restriction: Option<TurnRestriction>,
    _session_lock: SessionLease,
    _claim: Arc<()>,
}

impl SessionHost {
    /// Mount the isolated personal transcript store and catalog. Only a
    /// dedicated composition may hold this store and open its writer.
    pub fn install_persistent_uia_writer(
        &self,
        catalog: Arc<PersonalUiaCatalog>,
        transcripts: Arc<TranscriptStore>,
    ) -> Result<(), HostError> {
        if self.inner.profile.is_some() || self.is_draining() {
            return Err(unavailable());
        }
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        let mount = WriterMount::new(catalog, transcripts)?;
        authority
            .writer
            .set(WriterMounts::Legacy(Arc::new(mount)))
            .map_err(|_| unavailable())
    }

    /// Mount isolated transcripts for exact already-catalogued instances.
    /// Refuses duplicate instances, coordinator bindings, or storage aliases
    /// before making any writer visible to requests.
    pub fn install_persistent_uia_writers(
        &self,
        catalog: Arc<PersonalUiaCatalog>,
        instances: Vec<(AssistantInstanceRef, Arc<TranscriptStore>)>,
    ) -> Result<(), HostError> {
        if (self.inner.profile.is_some() && self.inner.profile_journals.is_none())
            || self.is_draining()
            || instances.is_empty()
            || instances.len() > usize::from(harw_protocol::uia::MAX_DISCOVERY_LIMIT)
        {
            return Err(unavailable());
        }
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        let mut mounts = HashMap::with_capacity(instances.len());
        let mut directories = HashSet::with_capacity(instances.len());
        let mut sessions = HashSet::with_capacity(instances.len());
        for (instance, transcripts) in instances {
            if instance.coordinator != authority.coordinator
                || instance.key.scope.issuer != authority.issuer
                || instance.key.scope.issuer_key_fingerprint != authority.issuer_key_fingerprint
                || mounts.contains_key(&instance)
            {
                return Err(unavailable());
            }
            let record = catalog
                .read_for_coordinator(&instance)?
                .ok_or_else(unavailable)?;
            if !sessions.insert(record.canonical_session.clone()) {
                return Err(unavailable());
            }
            let mut mount = WriterMount::new(Arc::clone(&catalog), transcripts)?;
            if let Some(profile) = &self.inner.profile_journals {
                mount.isolation = Some(profile.separate(
                    self.inner.driver.as_ref(),
                    &record.canonical_session,
                    &mount.transcripts,
                )?);
            }
            let identity = mount.directory.metadata()?;
            if !directories.insert((identity.dev(), identity.ino())) {
                return Err(unavailable());
            }
            mounts.insert(instance, Arc::new(mount));
        }
        authority
            .writer
            .set(WriterMounts::Exact(mounts))
            .map_err(|_| unavailable())
    }
}

impl HostConnection {
    /// Bind the exact dedicated client carrier's ordered mutation gate before
    /// hello. Route composition supplies the gate only after Client admission.
    #[doc(hidden)]
    pub fn bind_persistent_uia_send_gate(
        &mut self,
        gate: AssistantSendGate,
    ) -> Result<(), HostError> {
        if self.wire_minor.load(Ordering::Acquire) != 0
            || self.persistent_uia_client.is_none()
            || self.transport_admission.is_none()
            || self.persistent_uia_send.is_some()
        {
            return Err(unavailable());
        }
        self.persistent_uia_send = Some(gate);
        Ok(())
    }

    /// Take the exact writer and verify the durable horizon under ordered
    /// SendMessage authority. V0's personal transcript is append-only, so
    /// it has generation zero and never accepts a transient live cursor.
    pub fn acquire_persistent_uia_writer(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        target: AssistantTurnTarget,
    ) -> Result<AssistantTurnWriter, HostError> {
        self.acquire_personal_writer(admission, target, WriterHorizon::ExpectedHead)
    }

    fn acquire_personal_writer(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        target: AssistantTurnTarget,
        horizon: WriterHorizon,
    ) -> Result<AssistantTurnWriter, HostError> {
        if target.expected_head.generation != 0 || target.expected_head.live != 0 {
            return Err(HostError::Protocol(
                "invalid personal UIA durable cursor".into(),
            ));
        }
        let mount = self
            .persistent_uia_authority(AssistantCapability::SendMessage)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let session = &target.canonical_session;
        let (claim, session_lock) = self.with_personal_send(&admission, &target, &mount, || {
            let mut active = mount.claimed.lock().map_err(|_| unavailable())?;
            active.retain(|_, claim| claim.strong_count() != 0);
            let root = mount.transcripts.root();
            if active.contains_key(session) || SessionLease::held_here(root, session).is_some() {
                return Err(HostError::Busy(
                    "personal UIA transcript already has a writer".into(),
                ));
            }
            let session_lock = SessionLease::acquire(root, session, HolderKind::Gateway)?;
            match &horizon {
                WriterHorizon::ExpectedHead => {
                    mount.horizon(session, target.expected_head.durable, u64::MAX)?;
                }
                WriterHorizon::VerifiedSnapshot(snapshot) => {
                    let current = match snapshot {
                        Some(snapshot) => mount.transcripts.snapshot_is_current(session, snapshot)?,
                        None => harw_session_store::head(&mount.transcripts, session)?.len == 0,
                    };
                    if !current {
                        return Err(HostError::Revoked);
                    }
                }
            }
            let claim = Arc::new(());
            active.insert(session.clone(), Arc::downgrade(&claim));
            Ok((claim, session_lock))
        })?;
        let head = Mutex::new(Some(target.expected_head.durable));
        Ok(AssistantTurnWriter {
            connection: Arc::clone(self),
            admission,
            target,
            mount,
            head,
            restriction: None,
            _session_lock: session_lock,
            _claim: claim,
        })
    }

    /// Recheck the original sender, grant revision and model selection before
    /// reading additional scoped context, without claiming a second writer.
    /// The transcript writer independently enforces the current head.
    ///
    /// # Errors
    /// Denies replaced membership, carriers, grants, mounts and catalog targets.
    pub fn revalidate_persistent_uia_send_target(
        &self,
        admission: &AssistantAdmission,
        target: &AssistantTurnTarget,
    ) -> Result<(), HostError> {
        self.with_current_persistent_uia_send_target(admission, target, || Ok(()))
    }

    /// Run a short source admission operation under the exact live sender.
    /// Callers may acquire their source lock inside the callback and must not
    /// call back into sender admission or perform model or network I/O.
    pub fn with_current_persistent_uia_send_target<T>(
        &self,
        admission: &AssistantAdmission,
        target: &AssistantTurnTarget,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let mount = self
            .persistent_uia_authority(AssistantCapability::SendMessage)?
            .writer_for(admission.instance())
            .ok_or_else(unavailable)?;
        self.with_personal_send(admission, target, mount, action)
    }

    fn with_personal_send<T>(
        &self,
        admission: &AssistantAdmission,
        target: &AssistantTurnTarget,
        mount: &WriterMount,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if admission.connection != self.identity.connection
            || admission.capability != AssistantCapability::SendMessage
            || !admission
                .effective_capabilities
                .contains(&AssistantCapability::ReadConversation)
            || admission.instance != target.instance
        {
            return Err(HostError::Revoked);
        }
        let authority = self.persistent_uia_authority(AssistantCapability::SendMessage)?;
        let carrier = self
            .persistent_uia_send
            .as_ref()
            .ok_or(HostError::Revoked)?;
        let mut action = Some(action);
        let mut outcome = None;
        self.host
            .with_current_human(&self.identity, || {
                carrier(&mut || {
                    authority.grants.with_current_send(
                        &admission.instance,
                        &admission.member,
                        admission.grant_revision,
                        admission.expires_at,
                        &mut || {
                            if Timestamp::now() >= admission.expires_at {
                                return Err(HostError::Revoked);
                            }
                            let operation = action.take().ok_or(HostError::Revoked)?;
                            // Same order as host drain: human decision before
                            // owner epoch. Catalog CAS precedes transcript IO.
                            let _owner = self
                                .host
                                .owner_epoch_effect
                                .lock()
                                .map_err(|_| HostError::Revoked)?;
                            mount.confirm_directory()?;
                            let result = self
                                .host
                                .records
                                .with_stable_epoch(target.instance.coordinator.epoch.get(), || {
                                    mount.catalog.with_current_turn(
                                        &target.instance,
                                        target.config_revision,
                                        &target.canonical_session,
                                        &target.definition,
                                        &target.model_route,
                                        operation,
                                    )
                                })
                                .ok_or(HostError::Revoked)?;
                            outcome = Some(result);
                            Ok(())
                        },
                    )
                })
            })
            .ok_or(HostError::Revoked)??;
        outcome.ok_or(HostError::Revoked)?
    }
}

impl WriterMount {
    fn confirm_directory(&self) -> Result<(), HostError> {
        if let Some(isolation) = &self.isolation {
            isolation.confirm()?;
        }
        let candidate = File::from(open_dir_nofollow(self.transcripts.root())?);
        ensure_owned_directory(&candidate)?;
        let current = candidate.metadata()?;
        let pinned = self.directory.metadata()?;
        if current.mode() & 0o077 != 0
            || (current.dev(), current.ino()) != (pinned.dev(), pinned.ino())
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn horizon(
        &self,
        session: &SessionId,
        expected: u64,
        max_bytes: u64,
    ) -> Result<Option<TranscriptReader>, HostError> {
        // Pin before checking the head so an intervening append cannot swap
        // in a newer snapshot after an old expected head was accepted.
        let snapshot = match self.transcripts.snapshot_reader(session, max_bytes) {
            Ok(snapshot) => Some(snapshot),
            Err(SessionStoreError::NotFound { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        let observed = harw_session_store::head(&self.transcripts, session)?;
        if observed.next_sequence != expected
            || match &snapshot {
                Some(snapshot) => !self.transcripts.snapshot_is_current(session, snapshot)?,
                None => observed.len != 0,
            }
        {
            return Err(HostError::Busy(
                "personal UIA transcript head changed".into(),
            ));
        }
        Ok(snapshot)
    }
}

impl AssistantTurnWriter {
    fn check_restriction(&self) -> Result<(), HostError> {
        if self.restriction.as_ref().is_some_and(|check| !check()) {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn with_current_send<T>(
        &self,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.connection
            .with_personal_send(&self.admission, &self.target, &self.mount, || {
                self.check_restriction()?;
                action()
            })
    }

    /// Recheck live authority and the current durable head without writing.
    pub fn revalidate(&self) -> Result<(), HostError> {
        let session = &self.target.canonical_session;
        let head = self.head.lock().map_err(|_| unavailable())?;
        let expected = head.ok_or(HostError::Revoked)?;
        self.with_current_send(|| {
                self.mount.horizon(session, expected, u64::MAX).map(|_| ())
            })
    }

    /// Read the already pinned writer's canonical text history. Replay
    /// releases the policy locks while decoding and checks them again before
    /// returning any content. The trusted adapter supplies its byte budget.
    pub fn read_history(&self, max_bytes: NonZeroU64) -> Result<Vec<TurnItem>, HostError> {
        let session = &self.target.canonical_session;
        let head = self.head.lock().map_err(|_| unavailable())?;
        let expected = head.ok_or(HostError::Revoked)?;
        let snapshot = self.with_current_send(|| {
            self.mount.horizon(session, expected, max_bytes.get())
        })?;
        let mut history = Vec::new();
        let mut next = 0;
        if let Some(snapshot) = snapshot {
            for record in snapshot {
                let record = record?;
                if record.session_id != *session
                    || record.thread.as_str() != session.as_str()
                    || record.sequence != next
                {
                    return Err(HostError::Storage(
                        "invalid personal UIA history record".into(),
                    ));
                }
                next += 1;
                if record.kind == RecordKind::Lifecycle {
                    receipt::validate_lifecycle_record(&record)?;
                    continue;
                }
                if record.kind != RecordKind::Item {
                    return Err(HostError::Storage("invalid personal UIA history kind".into()));
                }
                let item: TurnItem = serde_json::from_value(record.payload)
                    .map_err(|_| HostError::Storage("invalid personal UIA history item".into()))?;
                if !valid_item(&item) {
                    return Err(HostError::Storage(
                        "invalid personal UIA history item".into(),
                    ));
                }
                history.push(item);
            }
        }
        if next != expected {
            return Err(HostError::Storage("incomplete personal UIA history".into()));
        }
        self.with_current_send(|| {
                self.mount
                    .horizon(session, expected, max_bytes.get())
                    .map(|_| ())
            })?;
        Ok(history)
    }

    /// Append one bounded foreground item to the exact canonical transcript.
    /// Failed publication requires a fresh authoritative read and admission.
    pub fn append_turn(&self, item: &TurnItem) -> Result<(), HostError> {
        self.append_turn_inner(item, None, |append| append())
    }

    /// Publish an assistant reply with its independently approved disclosure
    /// still held. The synchronous gate runs inside current sender admission
    /// and must invoke the supplied append exactly once on success.
    pub fn append_disclosed_reply(
        &self,
        item: &TurnItem,
        gate: impl FnOnce(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        self.append_disclosed_reply_until(item, self.admission.expires_at, gate)
    }

    /// Keep the sender and disclosure gates held and recheck the earliest
    /// deadline after transcript preparation, immediately before writing.
    pub fn append_disclosed_reply_until(
        &self,
        item: &TurnItem,
        expires_at: Timestamp,
        gate: impl FnOnce(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !matches!(item, TurnItem::AssistantMessage(_)) {
            return Err(HostError::Revoked);
        }
        let deadline = self.admission.expires_at.min(expires_at);
        self.append_turn_inner(item, Some(deadline), gate)
    }

    fn append_turn_inner(
        &self,
        item: &TurnItem,
        deadline: Option<Timestamp>,
        gate: impl FnOnce(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !valid_item(item) {
            return Err(HostError::Protocol("invalid personal UIA turn item".into()));
        }
        let payload = serde_json::to_value(item)
            .map_err(|_| HostError::Protocol("could not encode personal UIA turn item".into()))?;
        let session = &self.target.canonical_session;
        let mut head = self.head.lock().map_err(|_| unavailable())?;
        let sequence = head.take().ok_or(HostError::Revoked)?;
        let next = sequence
            .checked_add(1)
            .ok_or_else(|| HostError::Storage("personal UIA transcript exhausted".into()))?;
        self.with_current_send(|| {
                let snapshot = self.mount.horizon(session, sequence, u64::MAX)?;
                let mut payload = Some(payload);
                let mut committed = false;
                gate(&mut || {
                    self.check_restriction()?;
                    let payload = payload.take().ok_or(HostError::Revoked)?;
                    self.mount.transcripts.append_after_snapshot_with_deadline(
                        &TranscriptRecord {
                            session_id: session.clone(),
                            thread: ThreadRef::try_from_str(session.as_str()).map_err(|_| {
                                HostError::Storage("invalid personal UIA thread".into())
                            })?,
                            sequence,
                            recorded_at: Timestamp::now(),
                            kind: RecordKind::Item,
                            payload,
                        },
                        snapshot.as_ref(),
                        deadline,
                    )?;
                    committed = true;
                    Ok(())
                })?;
                committed.then_some(()).ok_or(HostError::Revoked)
            })?;
        *head = Some(next);
        Ok(())
    }
}

fn valid_item(item: &TurnItem) -> bool {
    let text_only = |content: &[ContentPart]| {
        !content.is_empty()
            && content
                .iter()
                .all(|part| matches!(part, ContentPart::Text { .. }))
    };
    match item {
        TurnItem::UserMessage(message) => {
            message.files.is_empty()
                && message.file_context.is_empty()
                && text_only(&message.content)
        }
        TurnItem::AssistantMessage(message) => text_only(&message.content),
        TurnItem::Error(_) => true,
        _ => false,
    }
}
