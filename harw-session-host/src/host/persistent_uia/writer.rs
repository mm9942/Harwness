//! An exclusive personal transcript writer with ordered per-append authority.

mod activity;
mod attachments;
mod persona_revision;
mod work_driver_activity;
pub use work_driver_activity::{AssistantWorkDriverOrigin, AssistantWorkDriverStatusProvider};
mod delivery;
mod history;
mod interaction;
pub use interaction::{
    AssistantInteractionCheck, AssistantInteractionHorizon, AssistantInteractionReceipt,
};
mod live;
mod receipt;
pub use activity::AssistantJobStatusProvider;
pub use attachments::{
    AssistantAttachmentRefused, AssistantAttachmentStore, AssistantAttachmentVault,
    AssistantDocumentText, AssistantStoredFiles, AssistantTurnFiles,
};
pub use delivery::{
    AssistantApprovalsProvider, AssistantAttachmentCapabilityProvider,
    AssistantAttachmentPutProvider, AssistantAttachmentReadProvider, AssistantAutomationProvider,
    AssistantCapabilitiesProvider, AssistantChatSettingsProvider, AssistantContactProvider,
    AssistantConversationVisit, AssistantCooperationProvider, AssistantDefenseProvider,
    AssistantDeliveryGuard, AssistantDeliveryScope, AssistantDevicesProvider,
    AssistantHistoryV2Details, AssistantHistoryV2Provider, AssistantHistoryV2Query,
    AssistantHistoryV2Read, AssistantInboxDeliveryGuard, AssistantIntentsProvider,
    AssistantLearningControlProvider, AssistantNotebook2Provider, AssistantNoticesProvider,
    AssistantPersonaEditorProvider, AssistantPolicyProvider, AssistantProjectProvider,
    AssistantProvisioningProvider, AssistantResultDecisionProvider,
    AssistantSessionControlProvider, AssistantSubmitV2Provider, AssistantThreadsProvider,
    AssistantTopicsProvider, AssistantTurnLiveProvider, AssistantWatchesProvider,
    AssistantWorkControlProvider, AssistantWorkListProvider, PersistentUiaReviewTargets,
};
pub use delivery::{
    AssistantLearningProvider, AssistantMemoryProvider, AssistantOutreachProvider,
    AssistantPlanningProvider, AssistantSchedulingProvider,
};
pub use delivery::{
    AssistantNotebookDeliveryGuard, AssistantNotebookWitness, AssistantSetupProjection,
    AssistantSetupProvider, AssistantSetupStepsSource,
};
pub use delivery::{AssistantWorkbenchProjection, AssistantWorkbenchProvider};
pub use receipt::{AssistantSubmitStatus, canonical_persistent_uia_user_message_id};
pub use receipt::{
    CompletedPersonalUiaReceipt, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
};
mod submit_horizon;
pub use history::{
    AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryPage,
    AssistantHistoryPartCursor, AssistantHistoryPartPage, AssistantHistoryRequest,
    AssistantHistoryRole, MAX_ASSISTANT_HISTORY_MESSAGES,
};
pub use submit_horizon::AssistantSubmitHorizon;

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
use harw_types::{ItemId, SessionId, ThreadRef};
use jiff::Timestamp;

use super::{
    AssistantAdmission, HostConnection, MountedAssistantAuthority, SessionHost, unavailable,
};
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
    /// The canonical session, or the session of a named thread of this
    /// instance.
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
    pub(super) fn unread_count(
        &self,
        instance: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        definition: &DefinitionRef,
    ) -> Result<u32, HostError> {
        let _slot = history::reader_permit()?;
        let binding = self
            .catalog
            .read_for_coordinator(instance)?
            .ok_or(HostError::NotFound)?;
        if binding.config_revision != config_revision || &binding.definition != definition {
            return Err(HostError::Revoked);
        }
        Ok(history::inbox_scan(self, &binding, None)?.unread)
    }

    // Both foreground turns and a short assistant-origin publication use
    // this same in-process exclusion and the same cross-process lease.
    fn claim(&self, session: &SessionId) -> Result<(Arc<()>, SessionLease), HostError> {
        let mut active = self.claimed.lock().map_err(|_| unavailable())?;
        active.retain(|_, claim| claim.strong_count() != 0);
        let root = self.transcripts.root();
        if active.contains_key(session) || SessionLease::held_here(root, session).is_some() {
            return Err(HostError::Busy(
                "personal UIA transcript already has a writer".into(),
            ));
        }
        let session_lock = SessionLease::acquire(root, session, HolderKind::Gateway)?;
        let claim = Arc::new(());
        active.insert(session.clone(), Arc::downgrade(&claim));
        Ok((claim, session_lock))
    }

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

struct WriterHead {
    sequence: u64,
    // Used only to budget the receipt. Completion still verifies the log.
    user: Option<ItemId>,
}

/// Exclusive writer for one admitted turn. Call blocking operations on the
/// composition's blocking executor. Never hold an authority gate around
/// model calls. Losing this handle releases the writer, including on error.
pub struct AssistantTurnWriter {
    connection: Arc<HostConnection>,
    admission: AssistantAdmission,
    target: AssistantTurnTarget,
    mount: Arc<WriterMount>,
    head: Mutex<Option<WriterHead>>,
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
            || instances.len() > harw_protocol::uia::MAX_PROFILE_ASSISTANTS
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
        history::ThreadGuard::new(self, Arc::clone(&mount)).separate(session)?;
        let (claim, session_lock) = self.with_personal_send(&admission, &target, &mount, || {
            let claim = mount.claim(session)?;
            match &horizon {
                WriterHorizon::ExpectedHead => {
                    mount.horizon(
                        session,
                        target.expected_head.durable,
                        history::MAX_TRANSCRIPT_BYTES,
                    )?;
                }
                WriterHorizon::VerifiedSnapshot(snapshot) => {
                    let current = match snapshot {
                        Some(snapshot) => {
                            mount.transcripts.snapshot_is_current(session, snapshot)?
                        }
                        None => harw_session_store::head(&mount.transcripts, session)?.len == 0,
                    };
                    if !current {
                        return Err(HostError::Revoked);
                    }
                }
            }
            Ok(claim)
        })?;
        let head = Mutex::new(Some(WriterHead {
            sequence: target.expected_head.durable,
            user: None,
        }));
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

    // Pin the prefix with the exact remaining file budget. The store verifies
    // this same snapshot under the append lock, including the original length.
    fn append_horizon(
        &self,
        record: &TranscriptRecord,
        reserve: u64,
    ) -> Result<Option<TranscriptReader>, HostError> {
        let bytes = encoded_bytes(record)?;
        let remaining = history::MAX_TRANSCRIPT_BYTES
            .checked_sub(bytes)
            .and_then(|remaining| remaining.checked_sub(reserve))
            .ok_or_else(transcript_full)?;
        self.horizon(&record.session_id, record.sequence, remaining)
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
        let expected = head.as_ref().ok_or(HostError::Revoked)?.sequence;
        self.with_current_send(|| {
            self.mount
                .horizon(session, expected, history::MAX_TRANSCRIPT_BYTES)
                .map(|_| ())
        })
    }

    /// Read the already pinned writer's canonical text history. Replay
    /// releases the policy locks while decoding and checks them again before
    /// returning any content. The trusted adapter supplies its byte budget.
    pub fn read_history(&self, max_bytes: NonZeroU64) -> Result<Vec<TurnItem>, HostError> {
        let session = &self.target.canonical_session;
        let head = self.head.lock().map_err(|_| unavailable())?;
        let expected = head.as_ref().ok_or(HostError::Revoked)?.sequence;
        let limit = max_bytes.get().min(history::MAX_TRANSCRIPT_BYTES);
        let snapshot = self.with_current_send(|| self.mount.horizon(session, expected, limit))?;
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
                    return Err(HostError::Storage(
                        "invalid personal UIA history kind".into(),
                    ));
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
        self.with_current_send(|| self.mount.horizon(session, expected, limit).map(|_| ()))?;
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
        let mut current = head.take().ok_or(HostError::Revoked)?;
        let sequence = current.sequence;
        current.sequence = sequence.checked_add(1).ok_or_else(transcript_full)?;
        if let TurnItem::UserMessage(message) = item {
            current.user = Some(message.id.clone());
        }
        let reserve = self.completion_reserve(item, &current)?;
        let record = TranscriptRecord {
            session_id: session.clone(),
            thread: ThreadRef::try_from_str(session.as_str())
                .map_err(|_| HostError::Storage("invalid personal UIA thread".into()))?,
            sequence,
            recorded_at: Timestamp::now(),
            kind: RecordKind::Item,
            payload,
        };
        self.with_current_send(|| {
            let snapshot = self.mount.append_horizon(&record, reserve)?;
            let mut record = Some(record);
            let mut committed = false;
            gate(&mut || {
                self.check_restriction()?;
                let record = record.take().ok_or(HostError::Revoked)?;
                self.mount.transcripts.append_after_snapshot_with_deadline(
                    &record,
                    snapshot.as_ref(),
                    deadline,
                )?;
                committed = true;
                Ok(())
            })?;
            committed.then_some(()).ok_or(HostError::Revoked)
        })?;
        *head = Some(current);
        Ok(())
    }
}

fn encoded_bytes(record: &TranscriptRecord) -> Result<u64, HostError> {
    let bytes = record.to_jsonl_line()?.len();
    if bytes > harw_session_store::reader::MAX_RECORD_BYTES {
        return Err(transcript_full());
    }
    u64::try_from(bytes).map_err(|_| transcript_full())
}

fn transcript_full() -> HostError {
    HostError::Storage("personal UIA transcript exhausted".into())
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
