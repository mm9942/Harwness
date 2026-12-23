//! Bounded, read-only projection of an authorized personal transcript.

mod parts;
pub use parts::{AssistantHistoryPartCursor, AssistantHistoryPartPage};

use std::{
    collections::VecDeque,
    num::{NonZeroU16, NonZeroU64},
    sync::Arc,
};

use harw_protocol::{
    items::{ContentPart, TurnItem},
    uia::{AssistantCapability, AssistantInstanceId, AssistantInstanceRef},
};
use harw_session_store::{RecordKind, SessionStoreError, TranscriptReader, TranscriptRecord};
use harw_types::{ItemId, SessionId, ThreadId};
use jiff::Timestamp;

use super::super::{AssistantAdmission, HostConnection, unavailable};
use super::{AssistantSubmitHorizon, AssistantTurnTarget, WriterMount};
use crate::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaRecord, ThreadKey},
};

pub const MAX_ASSISTANT_HISTORY_MESSAGES: u16 = 32;
/// Bounds the transcript file, not the model context: older turns of a long
/// conversation reach the model only as a summary.
pub(super) const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES;

static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Read history for a selected UIA. The host resolves the canonical storage
/// key and owner independently of this request.
pub struct AssistantHistoryRequest {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    pub before: Option<AssistantHistoryCursor>,
    pub limit: NonZeroU16,
}

/// An in-process pagination token. Raw transcript offsets and boundaries can
/// reveal invisible records, so this value has no serialization or debug API.
#[derive(Clone)]
pub struct AssistantHistoryCursor {
    instance: AssistantInstanceRef,
    member: VerifiedUserMembership,
    grant_revision: NonZeroU64,
    expires_at: Timestamp,
    config_revision: NonZeroU64,
    horizon: HistoryHorizon,
    before: u64,
}

impl AssistantHistoryCursor {
    fn admits(&self, admission: &AssistantAdmission, config_revision: NonZeroU64) -> bool {
        self.instance == admission.instance
            && self.member == admission.member
            && self.grant_revision == admission.grant_revision
            && self.expires_at == admission.expires_at
            && self.config_revision == config_revision
            && self.before != 0
            && self.before <= self.horizon.head
    }
}

pub struct AssistantHistoryPage {
    /// Authoritative instance and coordinator used for this page.
    pub instance: AssistantInstanceRef,
    /// Catalog revision verified on this exact instance.
    pub config_revision: NonZeroU64,
    /// Chronological visible messages. The first page contains the newest.
    pub messages: Vec<AssistantHistoryMessage>,
    /// Continue backwards under the same authorization and history horizon.
    pub next: Option<AssistantHistoryCursor>,
    delivery: AssistantSubmitHorizon,
    // Preserve the original selections independently of the public messages.
    parts: Vec<parts::PartPosition>,
    recorded_at: Vec<Timestamp>,
}

impl AssistantHistoryPage {
    /// Exact capture times from the visible items on this page, in transcript order.
    #[must_use]
    pub fn recorded_at(&self) -> &[Timestamp] {
        &self.recorded_at
    }

    /// Sealed read horizon for trusted submit composition. A transport
    /// should expose only its own bounded opaque token for this value.
    #[must_use]
    pub fn submit_horizon(&self) -> AssistantSubmitHorizon {
        self.delivery.clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AssistantHistoryRole {
    User,
    Assistant,
}

pub struct AssistantHistoryMessage {
    pub id: ItemId,
    pub role: AssistantHistoryRole,
    pub text: String,
    pub truncated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct HistoryHorizon {
    pub(super) head: u64,
    digest: [u8; 32],
    /// The named conversation of this prefix, None for the canonical one. Two
    /// empty transcripts have the same digest.
    thread: Option<ThreadKey>,
}

impl AssistantSubmitHorizon {
    /// The transcript that this proof covers.
    pub(super) fn session(&self) -> SessionId {
        self.horizon.thread.map_or_else(
            || self.binding.canonical_session.clone(),
            ThreadKey::session,
        )
    }

    /// Whether the proof belongs to exactly this conversation. None is the
    /// canonical one.
    #[must_use]
    pub fn selects_thread(&self, thread: Option<&ThreadId>) -> bool {
        match thread {
            None => self.horizon.thread.is_none(),
            Some(id) => ThreadKey::of(&self.binding, id)
                .is_ok_and(|selected| self.horizon.thread == Some(selected)),
        }
    }
}

struct PageProjection {
    messages: Vec<AssistantHistoryMessage>,
    horizon: HistoryHorizon,
    older_before: Option<u64>,
    parts: Vec<parts::PartPosition>,
    recorded_at: Vec<Timestamp>,
}

impl HostConnection {
    /// Read one page of the canonical conversation under the current exact
    /// ReadConversation grant. This opens a pinned read horizon without taking
    /// the session writer lease.
    pub async fn read_persistent_uia_history(
        &self,
        request: AssistantHistoryRequest,
    ) -> Result<AssistantHistoryPage, HostError> {
        self.read_persistent_uia_thread_history(request, None).await
    }

    /// Like [`Self::read_persistent_uia_history`] for a named conversation.
    /// None is the canonical one. A thread without a reservation is not found
    /// and never answered from another conversation.
    pub async fn read_persistent_uia_thread_history(
        &self,
        request: AssistantHistoryRequest,
        thread: Option<&ThreadId>,
    ) -> Result<AssistantHistoryPage, HostError> {
        let AssistantHistoryRequest {
            instance_id,
            config_revision,
            before,
            limit,
        } = request;
        if limit.get() > MAX_ASSISTANT_HISTORY_MESSAGES {
            return Err(HostError::Protocol(
                "invalid personal UIA history limit".into(),
            ));
        }
        let capability = AssistantCapability::ReadConversation;
        let admission = self.admit_persistent_uia(instance_id, capability).await?;
        if before
            .as_ref()
            .is_some_and(|cursor| !cursor.admits(&admission, config_revision))
        {
            return Err(HostError::Revoked);
        }
        let mount = self
            .persistent_uia_authority(capability)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let instance = admission.instance.clone();
        let requested = before.map(|cursor| (cursor.horizon, cursor.before));
        let (binding, projection) = scan_page(
            ThreadGuard::new(self, mount),
            instance,
            thread.cloned(),
            config_revision,
            requested,
            usize::from(limit.get()),
        )
        .await?;

        let next = projection
            .older_before
            .map(|before| AssistantHistoryCursor {
                instance: admission.instance.clone(),
                member: admission.member.clone(),
                grant_revision: admission.grant_revision,
                expires_at: admission.expires_at,
                config_revision: binding.config_revision,
                horizon: projection.horizon,
                before,
            });
        let page = AssistantHistoryPage {
            instance: admission.instance.clone(),
            config_revision: binding.config_revision,
            messages: projection.messages,
            parts: projection.parts,
            recorded_at: projection.recorded_at,
            next,
            delivery: AssistantSubmitHorizon {
                admission,
                binding,
                horizon: projection.horizon,
                restriction: None,
                history_only: false,
            },
        };
        self.revalidate_persistent_uia_history(&page).await?;
        Ok(page)
    }

    /// Recheck the page immediately before delivery on the same connection.
    /// The caller must independently verify outbound carrier liveness.
    pub async fn revalidate_persistent_uia_history(
        &self,
        page: &AssistantHistoryPage,
    ) -> Result<(), HostError> {
        let AssistantSubmitHorizon {
            admission, binding, ..
        } = &page.delivery;
        if page.instance != admission.instance || page.config_revision != binding.config_revision {
            return Err(HostError::Revoked);
        }
        self.revalidate_persistent_uia(admission).await?;
        let mount = self
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let instance = admission.instance.clone();
        let binding = binding.clone();
        let permit = reader_permit()?;
        let same_binding = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            mount.confirm_directory()?;
            Ok::<_, HostError>(
                mount.catalog.read_for_coordinator(&instance)?.as_ref() == Some(&binding),
            )
        })
        .await
        .map_err(|_| history_unavailable())??;
        if !same_binding {
            return Err(HostError::Revoked);
        }
        self.revalidate_persistent_uia(admission).await
    }

    /// Let the search of one admitted turn read every earlier visible message of
    /// exactly its conversation, oldest first and with its whole text. Blocking.
    /// The grants to send and to read are checked before and after the scan. The
    /// caller must discard everything it collected after an error.
    pub fn search_persistent_uia_history(
        &self,
        admission: &AssistantAdmission,
        target: &AssistantTurnTarget,
        visit: impl FnMut(AssistantHistoryMessage, Timestamp),
    ) -> Result<(), HostError> {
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
        let _permit = reader_permit()?;
        let session = &target.canonical_session;
        let durable = target.expected_head.durable;
        let pin = || {
            self.with_personal_send(admission, target, &mount, || {
                mount.horizon(session, durable, MAX_TRANSCRIPT_BYTES)
            })
        };
        // Decode outside the gate, then confirm the same head and grants.
        let snapshot = pin()?;
        visit_messages(session, snapshot.into_iter().flatten(), durable, visit)?;
        pin().map(|_| ())
    }

    /// Reserve the transcript of a named conversation. Trusted composition may
    /// call this only for a thread that the sealed store of this instance
    /// lists. It also restores the ownership file after a restore or an import,
    /// because a backup does not contain the session files of the catalog.
    ///
    /// # Errors
    /// Refuses a changed grant and a session with another owner. `Busy` means
    /// that nothing was reserved.
    pub async fn ensure_persistent_uia_thread(
        &self,
        admission: &AssistantAdmission,
        thread: &ThreadId,
    ) -> Result<SessionId, HostError> {
        self.revalidate_persistent_uia(admission).await?;
        let mount = self
            .persistent_uia_authority(admission.capability)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let (instance, thread) = (admission.instance.clone(), thread.clone());
        let session = tokio::task::spawn_blocking(move || {
            mount.confirm_directory()?;
            mount.catalog.ensure_thread_session(&instance, &thread)
        })
        .await
        .map_err(|_| history_unavailable())??;
        self.revalidate_persistent_uia(admission).await?;
        Ok(session)
    }

    /// Let the search of one admitted turn read another conversation of the
    /// same instance, None for the canonical one. The owner must have asked for
    /// it in this turn. `target` stays the conversation of the turn: it is the
    /// authority and not what is searched. Blocking. The caller must discard
    /// everything it collected after an error.
    ///
    /// # Errors
    /// Refuses changed grants and a thread without a reservation. A transcript
    /// that cannot be read is an error and never an empty conversation.
    pub fn search_persistent_uia_thread(
        &self,
        admission: &AssistantAdmission,
        target: &AssistantTurnTarget,
        thread: Option<&ThreadId>,
        mut visit: impl FnMut(AssistantHistoryMessage, Timestamp),
    ) -> Result<(), HostError> {
        let mount = self
            .persistent_uia_authority(AssistantCapability::SendMessage)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let _permit = reader_permit()?;
        let guard = ThreadGuard::new(self, Arc::clone(&mount));
        let select = || {
            let binding = mount
                .catalog
                .read_for_coordinator(admission.instance())?
                .ok_or(HostError::NotFound)?;
            guard.select(&binding, thread)
        };
        let (session, snapshot) = self.with_personal_send(admission, target, &mount, || {
            let session = select()?;
            let snapshot = snapshot(&mount, &session)?;
            Ok((session, snapshot))
        })?;
        // Decode outside the gate, then confirm the same grants and session.
        scan_horizon(&session, snapshot.into_iter().flatten(), None, |record| {
            visit_record(record, &mut visit)
        })?;
        self.with_personal_send(admission, target, &mount, || {
            if select()? == session {
                Ok(())
            } else {
                Err(HostError::Revoked)
            }
        })
    }
}

/// Resolves the conversations of one mount. The separation from the journals of
/// the profile covers only the canonical session at the mount, so that of a
/// thread is confirmed at each use.
pub(super) struct ThreadGuard {
    host: Arc<crate::host::HostInner>,
    mount: Arc<WriterMount>,
}

impl ThreadGuard {
    pub(super) fn new(connection: &HostConnection, mount: Arc<WriterMount>) -> Self {
        Self {
            host: Arc::clone(&connection.host),
            mount,
        }
    }

    fn select(
        &self,
        binding: &PersonalUiaRecord,
        thread: Option<&ThreadId>,
    ) -> Result<SessionId, HostError> {
        let Some(thread) = thread else {
            return Ok(binding.canonical_session.clone());
        };
        let session = self
            .mount
            .catalog
            .thread_session(binding, thread)?
            .ok_or(HostError::NotFound)?;
        self.separate(&session)?;
        Ok(session)
    }

    pub(super) fn separate(&self, session: &SessionId) -> Result<(), HostError> {
        if ThreadKey::from_session(session).is_some()
            && let Some(profile) = &self.host.profile_journals
        {
            profile.separate(self.host.driver.as_ref(), session, &self.mount.transcripts)?;
        }
        Ok(())
    }
}

/// None is a conversation without any message yet.
fn snapshot(
    mount: &WriterMount,
    session: &SessionId,
) -> Result<Option<TranscriptReader>, HostError> {
    match mount
        .transcripts
        .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
    {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(SessionStoreError::NotFound { .. }) => Ok(None),
        Err(_) => Err(history_unavailable()),
    }
}

fn visit_messages(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    durable: u64,
    mut visit: impl FnMut(AssistantHistoryMessage, Timestamp),
) -> Result<(), HostError> {
    let horizon = scan_horizon(session, records, None, |record| {
        visit_record(record, &mut visit)
    })?;
    if horizon.head != durable {
        return Err(history_unavailable());
    }
    Ok(())
}

fn visit_record(
    record: TranscriptRecord,
    visit: &mut impl FnMut(AssistantHistoryMessage, Timestamp),
) -> Result<(), HostError> {
    if record.kind == RecordKind::Item
        && let Some(message) = whole_message(record.payload)?
    {
        visit(message, record.recorded_at);
    }
    Ok(())
}

async fn scan_page(
    guard: ThreadGuard,
    instance: AssistantInstanceRef,
    thread: Option<ThreadId>,
    config_revision: NonZeroU64,
    requested: Option<(HistoryHorizon, u64)>,
    limit: usize,
) -> Result<(PersonalUiaRecord, PageProjection), HostError> {
    let permit = reader_permit()?;
    tokio::task::spawn_blocking(move || {
        // Keep the bound even if the request future is cancelled.
        let _permit = permit;
        let mount = &guard.mount;
        mount.confirm_directory()?;
        let binding = mount
            .catalog
            .read_for_coordinator(&instance)?
            .ok_or(HostError::NotFound)?;
        if binding.config_revision != config_revision {
            return Err(HostError::Revoked);
        }
        let session = guard.select(&binding, thread.as_ref())?;
        // A cursor never continues in another conversation.
        if requested
            .is_some_and(|(horizon, _)| horizon.thread != ThreadKey::from_session(&session))
        {
            return Err(HostError::Revoked);
        }
        let snapshot = snapshot(mount, &session)?;
        let page = project(&session, snapshot.into_iter().flatten(), requested, limit)?;
        Ok((binding, page))
    })
    .await
    .map_err(|_| history_unavailable())?
}

pub(super) fn reader_permit() -> Result<tokio::sync::SemaphorePermit<'static>, HostError> {
    READERS
        .try_acquire()
        .map_err(|_| HostError::Busy("personal UIA history busy".into()))
}

pub(super) fn verify_horizon(
    session: &SessionId,
    snapshot: &mut Option<TranscriptReader>,
    horizon: HistoryHorizon,
) -> Result<(), HostError> {
    scan_horizon(
        session,
        snapshot.as_mut().into_iter().flatten(),
        Some(horizon),
        |_| Ok(()),
    )
    .map(|_| ())
}

// Every projection authenticates the same prefix, including invisible rows.
// A later append cannot change the horizon of an existing continuation.
pub(super) fn scan_horizon(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    expected: Option<HistoryHorizon>,
    visit: impl FnMut(TranscriptRecord) -> Result<(), HostError>,
) -> Result<HistoryHorizon, HostError> {
    scan_with_prefix(session, records, expected, None, visit)
}

fn scan_with_prefix(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    expected: Option<HistoryHorizon>,
    prefix: Option<&crate::uia_catalog::ReadPosition>,
    mut visit: impl FnMut(TranscriptRecord) -> Result<(), HostError>,
) -> Result<HistoryHorizon, HostError> {
    let mut records = records.into_iter();
    let mut next_record = 0u64;
    let mut digest = blake3::Hasher::new_derive_key("harw/personal-uia/history-horizon/v1");
    while expected.is_none_or(|horizon| next_record < horizon.head) {
        let Some(record) = records.next() else { break };
        let record = record.map_err(|_| history_unavailable())?;
        if record.session_id != *session
            || record.thread.as_str() != session.as_str()
            || record.sequence != next_record
        {
            return Err(history_unavailable());
        }
        let line = record.to_jsonl_line().map_err(|_| history_unavailable())?;
        digest.update(line.as_bytes());
        next_record = next_record.checked_add(1).ok_or_else(history_unavailable)?;
        if prefix
            .is_some_and(|p| p.head == next_record && digest.finalize().as_bytes() != &p.digest)
        {
            return Err(HostError::Revoked);
        }
        visit(record)?;
    }
    if prefix.is_some_and(|p| p.head > next_record || p.head == 0) {
        return Err(HostError::Revoked);
    }
    let horizon = HistoryHorizon {
        head: next_record,
        // The inbox stores this same digest, so it names no conversation.
        digest: *digest.finalize().as_bytes(),
        thread: ThreadKey::from_session(session),
    };
    if expected.is_some_and(|previous| previous != horizon) {
        return Err(HostError::Revoked);
    }
    Ok(horizon)
}

pub(super) struct InboxScan {
    pub(super) previous: Option<crate::uia_catalog::ReadPosition>,
    pub(super) unread: u32,
    pub(super) latest_unread: Option<ItemId>,
    pub(super) head: u64,
    pub(super) digest: [u8; 32],
}

pub(super) fn inbox_scan(
    mount: &WriterMount,
    binding: &PersonalUiaRecord,
    through: Option<&ItemId>,
) -> Result<InboxScan, HostError> {
    mount.confirm_directory()?;
    let previous = mount.catalog.read_position(binding)?;
    let session = &binding.canonical_session;
    let snapshot = snapshot(mount, session)?;
    scan_inbox(session, snapshot.into_iter().flatten(), previous, through)
}

fn scan_inbox(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    previous: Option<crate::uia_catalog::ReadPosition>,
    through: Option<&ItemId>,
) -> Result<InboxScan, HostError> {
    let mut latest = None;
    let mut matches = 0u32;
    let mut unread = 0_u32;
    let mut latest_unread = None;
    // Duplicate visible IDs cannot identify a unique notification. The
    // complete scan is already bounded by MAX_TRANSCRIPT_BYTES.
    let mut visible_ids = std::collections::HashSet::new();
    let horizon = scan_with_prefix(session, records, None, previous.as_ref(), |record| {
        if record.kind == RecordKind::Item
            && let Some(message) = visible_message(record.payload)?
        {
            if !visible_ids.insert(message.id.clone()) {
                return Err(HostError::Revoked);
            }
            if through == Some(&message.id) {
                matches = matches.saturating_add(1);
            }
            if message.role == AssistantHistoryRole::Assistant
                && previous.as_ref().is_none_or(|p| record.sequence >= p.head)
            {
                unread = unread.saturating_add(1);
                latest_unread = Some(message.id.clone());
            }
            latest = Some(message.id);
        }
        if previous
            .as_ref()
            .is_some_and(|p| p.head == record.sequence + 1 && latest.as_ref() != Some(&p.latest))
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    })?;
    if through.is_some() && (through != latest.as_ref() || matches != 1) {
        return Err(HostError::Revoked);
    }
    Ok(InboxScan {
        previous,
        unread,
        latest_unread,
        head: horizon.head,
        digest: horizon.digest,
    })
}

fn project(
    session: &SessionId,
    records: impl IntoIterator<Item = Result<TranscriptRecord, SessionStoreError>>,
    requested: Option<(HistoryHorizon, u64)>,
    limit: usize,
) -> Result<PageProjection, HostError> {
    let mut messages = VecDeque::with_capacity(limit);
    let mut older_visible = false;
    let expected = requested.map(|(horizon, _)| horizon);
    let horizon = scan_horizon(session, records, expected, |record| {
        if requested.is_some_and(|(_, before)| record.sequence >= before)
            || record.kind != RecordKind::Item
        {
            return Ok(());
        }
        let sequence = record.sequence;
        if let Some(message) = visible_message(record.payload)? {
            if messages.len() == limit {
                messages.pop_front();
                older_visible = true;
            }
            messages.push_back((sequence, message, record.recorded_at));
        }
        Ok(())
    })?;
    let older_before = messages
        .front()
        .map(|(sequence, _, _)| *sequence)
        .filter(|_| older_visible);
    let parts = messages
        .iter()
        .filter(|(_, message, _)| message.truncated)
        .map(|(sequence, message, _)| parts::PartPosition::after_first(*sequence, message))
        .collect::<Result<_, _>>()?;
    Ok(PageProjection {
        recorded_at: messages.iter().map(|(_, _, stamp)| *stamp).collect(),
        messages: messages
            .into_iter()
            .map(|(_, message, _)| message)
            .collect(),
        horizon,
        older_before,
        parts,
    })
}

fn visible_message(
    payload: serde_json::Value,
) -> Result<Option<AssistantHistoryMessage>, HostError> {
    visible_slice(payload, 0)
}

/// The complete text for a search, which must not miss a word behind the page
/// limit. The store already bounds each record.
fn whole_message(
    payload: serde_json::Value,
) -> Result<Option<AssistantHistoryMessage>, HostError> {
    let Some((id, role, content)) = visible_content(payload)? else {
        return Ok(None);
    };
    let text = content
        .into_iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } if !text.is_empty() => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok((!text.is_empty()).then_some(AssistantHistoryMessage {
        id,
        role,
        text,
        truncated: false,
    }))
}

/// Only a message of the owner or the assistant with a valid ID is visible.
fn visible_content(
    payload: serde_json::Value,
) -> Result<Option<(ItemId, AssistantHistoryRole, Vec<ContentPart>)>, HostError> {
    match payload.get("type").and_then(serde_json::Value::as_str) {
        Some("user_message" | "assistant_message") => {}
        Some(_) => return Ok(None),
        None => return Err(history_unavailable()),
    }
    let item: TurnItem = serde_json::from_value(payload).map_err(|_| history_unavailable())?;
    let (id, role, content) = match item {
        TurnItem::UserMessage(message) => (message.id, AssistantHistoryRole::User, message.content),
        TurnItem::AssistantMessage(message) => {
            (message.id, AssistantHistoryRole::Assistant, message.content)
        }
        _ => return Err(history_unavailable()),
    };
    if id.as_str().len() > 128
        || !id
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        return Err(history_unavailable());
    }
    Ok(Some((id, role, content)))
}

fn visible_slice(
    payload: serde_json::Value,
    mut offset: usize,
) -> Result<Option<AssistantHistoryMessage>, HostError> {
    let Some((id, role, content)) = visible_content(payload)? else {
        return Ok(None);
    };
    let mut text = String::new();
    let mut truncated = false;
    let mut first = true;
    for part in content {
        let ContentPart::Text { text: part } = part else {
            continue;
        };
        if part.is_empty() {
            continue;
        }
        // A separator belongs to the projected text even when the previous
        // part was entirely skipped or the separator alone fills this slice.
        if (!first && !append_visible(&mut text, &mut offset, "\n")?)
            || !append_visible(&mut text, &mut offset, &part)?
        {
            truncated = true;
            break;
        }
        first = false;
    }
    Ok((!text.is_empty()).then_some(AssistantHistoryMessage {
        id,
        role,
        text,
        truncated,
    }))
}

// Skip and copy only complete UTF-8 characters. The return value indicates
// whether all of this piece fit in the requested slice.
fn append_visible(out: &mut String, skip: &mut usize, piece: &str) -> Result<bool, HostError> {
    if *skip >= piece.len() {
        *skip -= piece.len();
        return Ok(true);
    }
    let rest = piece.get(*skip..).ok_or(HostError::Revoked)?;
    *skip = 0;
    let mut end = rest.len().min(MAX_MESSAGE_BYTES - out.len());
    while !rest.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&rest[..end]);
    Ok(end == rest.len())
}

fn history_unavailable() -> HostError {
    HostError::Storage("personal UIA history unavailable".into())
}

#[cfg(test)]
mod tests {
    use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt as _};

    use harw_protocol::uia::{
        AssistantInstanceKey, AssistantScope, CoordinatorRef, DefinitionRef,
    };
    use harw_types::{ContentDigest, NodeId, TenantId, ThreadRef};
    use serde_json::json;

    use super::*;
    use crate::{
        HostConfig, SessionHost,
        approvals::MemoryApprovals,
        driver::{
            CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome,
        },
        replay::MemoryTranscripts,
        uia_catalog::PersonalUiaCatalog,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn item(
        session: &SessionId,
        sequence: u64,
        payload: serde_json::Value,
    ) -> Result<TranscriptRecord, harw_types::InvalidId> {
        Ok(TranscriptRecord {
            session_id: session.clone(),
            thread: ThreadRef::try_from_str(session.as_str())?,
            sequence,
            recorded_at: Timestamp::UNIX_EPOCH,
            kind: RecordKind::Item,
            payload,
        })
    }

    fn user(id: &str, text: &str) -> serde_json::Value {
        json!({
            "type": "user_message",
            "id": id,
            "content": [{"type": "text", "text": text}],
            "file_context": "private attachment text"
        })
    }

    /// Runs no turn. Only the conversations of one instance are read here.
    struct NoTurns;

    fn no_turns<T: Send + 'static>() -> DriverFuture<'static, T> {
        Box::pin(async { Err(HostError::NotImplemented("test turn")) })
    }

    impl TurnDriver for NoTurns {
        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            no_turns()
        }

        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            no_turns()
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            no_turns()
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            no_turns()
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    struct Fixture {
        _root: tempfile::TempDir,
        host: SessionHost,
        mount: Arc<WriterMount>,
        record: PersonalUiaRecord,
    }

    type Requested = Option<(HistoryHorizon, u64)>;

    impl Fixture {
        fn open() -> Result<Self, Box<dyn std::error::Error>> {
            let root = tempfile::tempdir()?;
            let path = |name: &str| root.path().join(name);
            for name in ["state", "catalog", "transcripts"] {
                DirBuilder::new().mode(0o700).create(path(name))?;
            }
            let host = SessionHost::open(
                HostConfig::new(path("state")),
                Arc::new(NoTurns),
                Arc::new(MemoryTranscripts::new()),
                Arc::new(MemoryApprovals::new()),
            )?;
            let record = PersonalUiaRecord {
                created_at: None,
                lifecycle: Default::default(),
                profile_policy: None,
                instance: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: NodeId::try_from_str("issuer")?,
                        issuer_key_fingerprint: [23; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "owner".into(),
                    },
                    instance_id: AssistantInstanceId::parse("uia-threads")?,
                },
                coordinator_node: NodeId::try_from_str("coordinator")?,
                coordinator_key: [29; 32],
                canonical_session: SessionId::new(),
                definition: DefinitionRef {
                    id: "uia-threads".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"uia-threads"),
                },
                config_revision: NonZeroU64::MIN,
                model_route: None,
            };
            let catalog = PersonalUiaCatalog::open(&path("catalog"))?;
            catalog.compare_and_set(None, &record)?;
            let transcripts = harw_session_store::TranscriptStore::new(&path("transcripts"));
            let mount = WriterMount::new(Arc::new(catalog), Arc::new(transcripts))?;
            Ok(Self {
                _root: root,
                host,
                mount: Arc::new(mount),
                record,
            })
        }

        fn say(&self, session: &SessionId, sequence: u64, id: &str) -> TestResult {
            let row = item(session, sequence, user(id, "hello"))?;
            Ok(self.mount.transcripts.append(&row)?)
        }

        async fn page(
            &self,
            thread: Option<&ThreadId>,
            requested: Requested,
        ) -> Result<PageProjection, HostError> {
            let instance = AssistantInstanceRef {
                key: self.record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: self.record.coordinator_node.clone(),
                    key_fingerprint: self.record.coordinator_key,
                    epoch: NonZeroU64::MIN,
                },
            };
            // Other tests of this process may hold the few reader slots.
            loop {
                let page = scan_page(
                    ThreadGuard {
                        host: Arc::clone(&self.host.inner),
                        mount: Arc::clone(&self.mount),
                    },
                    instance.clone(),
                    thread.cloned(),
                    self.record.config_revision,
                    requested,
                    1,
                )
                .await;
                match page {
                    Err(HostError::Busy(_)) => tokio::task::yield_now().await,
                    page => return page.map(|(_, page)| page),
                }
            }
        }
    }

    fn ids(page: &PageProjection) -> Vec<&str> {
        page.messages
            .iter()
            .map(|message| message.id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn a_thread_is_read_only_from_its_own_transcript() -> TestResult {
        let fixture = Fixture::open()?;
        let canonical = &fixture.record.canonical_session;
        let thread = ThreadId::try_from_str("thread-1")?;
        for (sequence, id) in (0..).zip(["main-1", "main-2"]) {
            fixture.say(canonical, sequence, id)?;
        }
        // Unknown, so nothing of another conversation is shown.
        assert!(matches!(
            fixture.page(Some(&thread), None).await,
            Err(HostError::NotFound)
        ));
        let session = fixture
            .mount
            .catalog
            .reserve_thread_session(&fixture.record, &thread)?;
        let empty = fixture.page(Some(&thread), None).await?;
        assert!(empty.messages.is_empty() && empty.horizon.head == 0);
        for (sequence, id) in (0..).zip(["side-1", "side-2"]) {
            fixture.say(&session, sequence, id)?;
        }
        let main = fixture.page(None, None).await?;
        let side = fixture.page(Some(&thread), None).await?;
        assert_eq!(ids(&main), ["main-2"]);
        assert_eq!(ids(&side), ["side-2"]);

        // A cursor continues only in the conversation it was issued for.
        let next = |page: &PageProjection| page.older_before.map(|at| (page.horizon, at));
        assert!(next(&main).is_some() && next(&side).is_some());
        let older = fixture.page(None, next(&main)).await?;
        assert_eq!(ids(&older), ["main-1"]);
        let older = fixture.page(Some(&thread), next(&side)).await?;
        assert_eq!(ids(&older), ["side-1"]);
        for (thread, foreign) in [(Some(&thread), next(&main)), (None, next(&side))] {
            assert!(matches!(
                fixture.page(thread, foreign).await,
                Err(HostError::Revoked)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_horizon_names_its_thread_and_keeps_the_stored_digest() -> TestResult {
        let fixture = Fixture::open()?;
        let canonical = fixture.record.canonical_session.clone();
        let thread = ThreadId::try_from_str("thread-1")?;
        let session = ThreadKey::of(&fixture.record, &thread)?.session();
        let scan = |session: &SessionId, rows: &[TranscriptRecord]| {
            scan_horizon(session, rows.iter().cloned().map(Ok), None, |_| Ok(()))
        };
        let (main, side) = (scan(&canonical, &[])?, scan(&session, &[])?);
        // Both are empty, and neither proof fits the other conversation.
        assert!(main.head == side.head && main.digest == side.digest);
        assert!(main != side);
        assert!(scan_horizon(&session, [], Some(main), |_| Ok(())).is_err());

        // The read position of the inbox stores this digest.
        let rows = [item(&canonical, 0, user("first", "hello"))?];
        let mut expected = blake3::Hasher::new_derive_key("harw/personal-uia/history-horizon/v1");
        expected.update(rows[0].to_jsonl_line()?.as_bytes());
        assert_eq!(
            &scan(&canonical, &rows)?.digest,
            expected.finalize().as_bytes()
        );
        Ok(())
    }

    #[test]
    fn record_times_follow_visible_items_across_parts_clock_rollback_and_pagination() -> TestResult
    {
        let session = SessionId::new();
        let mut rows = [
            item(&session, 0, user("first", "earlier"))?,
            item(&session, 1, json!({"type": "reasoning", "text": "hidden"}))?,
            item(&session, 2, user("long", &"ä".repeat(MAX_MESSAGE_BYTES)))?,
            item(&session, 3, user("last", "later"))?,
        ];
        for (row, second) in rows.iter_mut().zip([10, 11, 12, 9]) {
            row.recorded_at = Timestamp::new(second, 123_456_789)?;
        }
        let current = project(&session, rows.iter().cloned().map(Ok), None, 2)?;
        assert_eq!(
            current.recorded_at,
            [rows[2].recorded_at, rows[3].recorded_at]
        );
        assert_eq!(current.parts.len(), 1);
        let cursor = Some((current.horizon, current.older_before.ok_or("older page")?));
        let older = project(&session, rows.iter().cloned().map(Ok), cursor, 2)?;
        assert_eq!(older.recorded_at, [rows[0].recorded_at]);
        rows[2].recorded_at = Timestamp::new(12, 123_456_790)?;
        assert!(project(&session, rows.into_iter().map(Ok), cursor, 2).is_err());
        Ok(())
    }

    #[test]
    fn a_search_visits_every_whole_message_in_order_or_fails() -> TestResult {
        let session = SessionId::new();
        let long = format!("{} garden", "ä".repeat(MAX_MESSAGE_BYTES));
        let mut rows = vec![
            item(&session, 0, user("first", "hello"))?,
            item(&session, 1, json!({"type": "reasoning", "text": "hidden"}))?,
            item(
                &session,
                2,
                json!({
                    "type": "assistant_message", "id": "reply",
                    "content": [
                        {"type": "text", "text": long},
                        {"type": "text", "text": ""},
                        {"type": "text", "text": "end"}
                    ],
                    "phase": "final_answer",
                }),
            )?,
        ];
        for (row, second) in rows.iter_mut().zip([10, 11, 12]) {
            row.recorded_at = Timestamp::new(second, 0)?;
        }
        let mut seen = Vec::new();
        visit_messages(&session, rows.iter().cloned().map(Ok), 3, |message, at| {
            seen.push((message, at));
        })?;
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0.id, ItemId::from_str("first"));
        assert!(seen[0].0.role == AssistantHistoryRole::User);
        assert_eq!(seen[0].0.text, "hello");
        assert_eq!(seen[0].1, rows[0].recorded_at);
        assert_eq!(seen[1].0.id, ItemId::from_str("reply"));
        assert!(seen[1].0.role == AssistantHistoryRole::Assistant);
        assert_eq!(seen[1].0.text, format!("{long}\nend"));
        assert!(!seen[1].0.truncated);
        assert_eq!(seen[1].1, rows[2].recorded_at);

        let fails = |rows: Vec<TranscriptRecord>, durable| {
            visit_messages(&session, rows.into_iter().map(Ok), durable, |_, _| {}).is_err()
        };
        assert!(fails(rows.clone(), 2));
        assert!(fails(rows.clone(), 4));
        assert!(fails(Vec::new(), 1));
        let mut gap = rows.clone();
        gap.remove(1);
        assert!(fails(gap, 2));
        rows.push(item(&SessionId::new(), 3, user("foreign", "private"))?);
        assert!(fails(rows, 4));
        Ok(())
    }

    #[test]
    fn read_position_only_advances_to_one_exact_visible_message() -> TestResult {
        let session = SessionId::new();
        let reply = |id: &str| {
            json!({
                "type":"assistant_message", "id":id,
                "content":[{"type":"text","text":"visible reply"}], "phase":"final_answer",
            })
        };
        let mut records = vec![
            item(&session, 0, user("user", "hello"))?,
            item(&session, 1, reply("one"))?,
            item(&session, 2, json!({"type":"reasoning","text":"private"}))?,
        ];
        let latest = ItemId::from_str("one");
        let initial = scan_inbox(
            &session,
            records.iter().cloned().map(Ok),
            None,
            Some(&latest),
        )?;
        assert_eq!(initial.unread, 1);
        assert_eq!(initial.latest_unread.as_ref(), Some(&latest));
        let cursor = crate::uia_catalog::ReadPosition {
            scope: harw_types::ContentDigest::of(b"owner and instance"),
            head: initial.head,
            digest: initial.digest,
            latest: latest.clone(),
        };
        let observed = scan_inbox(
            &session,
            records.iter().cloned().map(Ok),
            Some(cursor.clone()),
            None,
        )?;
        assert_eq!(observed.unread, 0);
        assert!(observed.latest_unread.is_none());
        records.push(item(&session, 3, reply("two"))?);
        let observed = scan_inbox(
            &session,
            records.iter().cloned().map(Ok),
            Some(cursor.clone()),
            None,
        )?;
        assert_eq!(observed.unread, 1);
        assert_eq!(observed.latest_unread, Some(ItemId::from_str("two")));
        assert!(
            scan_inbox(
                &session,
                records.iter().cloned().map(Ok),
                Some(cursor.clone()),
                Some(&latest)
            )
            .is_err()
        );
        records.push(item(&session, 4, reply("one"))?);
        assert!(scan_inbox(&session, records.iter().cloned().map(Ok), None, None).is_err());
        assert!(
            scan_inbox(
                &session,
                records.iter().cloned().map(Ok),
                None,
                Some(&latest)
            )
            .is_err()
        );
        records[2].payload = json!({"type":"reasoning","text":"changed"});
        assert!(scan_inbox(&session, records.into_iter().map(Ok), Some(cursor), None).is_err());
        Ok(())
    }

    #[test]
    fn history_continues_its_visible_prefix_after_a_concurrent_append() -> TestResult {
        let session = SessionId::new();
        let initial = vec![
            item(&session, 0, user("first", "hello"))?,
            item(
                &session,
                1,
                json!({"type": "error", "detail": "internal trace"}),
            )?,
            item(
                &session,
                2,
                json!({
                    "type": "assistant_message",
                    "id": "reply",
                    "content": [{"type": "text", "text": "hello back"}],
                    "phase": "final_answer"
                }),
            )?,
            item(
                &session,
                3,
                json!({"type": "reasoning", "text": "hidden reasoning"}),
            )?,
        ];
        let latest = project(&session, initial.iter().cloned().map(Ok), None, 1)?;
        assert_eq!(latest.messages.len(), 1);
        assert!(latest.messages[0].role == AssistantHistoryRole::Assistant);
        assert_eq!(latest.messages[0].text, "hello back");
        let before = latest.older_before.ok_or("missing continuation")?;
        let cursor = Some((latest.horizon, before));

        let mut appended = initial;
        appended.push(item(&session, 4, user("late", "later"))?);
        let earlier = project(&session, appended.iter().cloned().map(Ok), cursor, 1)?;
        assert_eq!(earlier.messages.len(), 1);
        assert!(earlier.messages[0].role == AssistantHistoryRole::User);
        assert_eq!(earlier.messages[0].text, "hello");
        assert!(earlier.older_before.is_none());

        // Even a same-length hidden rewrite invalidates an older horizon.
        appended[1].payload = json!({"type": "error", "detail": "modified trace"});
        assert!(matches!(
            project(&session, appended.into_iter().map(Ok), cursor, 1),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn history_slices_preserve_exact_separators_and_utf8_boundaries() -> TestResult {
        for width in [
            MAX_MESSAGE_BYTES - 2,
            MAX_MESSAGE_BYTES - 1,
            MAX_MESSAGE_BYTES,
        ] {
            let first = "x".repeat(width);
            let second = "⚓".repeat(MAX_MESSAGE_BYTES / 3 + 1);
            let payload = json!({
                "type": "user_message", "id": "long",
                "content": [
                    {"type": "text", "text": first},
                    {"type": "image_url", "url": "private", "detail": null},
                    {"type": "text", "text": ""},
                    {"type": "text", "text": second}
                ],
                "file_context": "private"
            });
            let expected = format!("{first}\n{second}");
            let mut joined = String::new();
            while joined.len() < expected.len() {
                let piece = visible_slice(payload.clone(), joined.len())?.ok_or("missing text")?;
                assert!(!piece.text.is_empty() && piece.text.len() <= MAX_MESSAGE_BYTES);
                joined.push_str(&piece.text);
                assert_eq!(piece.truncated, joined.len() < expected.len());
            }
            assert_eq!(joined, expected);
            assert!(visible_slice(payload, joined.len())?.is_none());
        }
        assert!(matches!(
            visible_slice(user("boundary", "⚓"), 1),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn history_bounds_text_and_refuses_malformed_or_foreign_sources() -> TestResult {
        let large = format!("{}⚓", "x".repeat(MAX_MESSAGE_BYTES - 1));
        let message = visible_message(user("bounded", &large))?.ok_or("lost text")?;
        assert_eq!(message.text.len(), MAX_MESSAGE_BYTES - 1);
        assert!(message.truncated);

        let bad = user("with untrusted whitespace", "hello");
        assert!(visible_message(bad).is_err());
        assert!(visible_message(json!({"type": "user_message", "id": "missing-content"})).is_err());

        let session = SessionId::new();
        let foreign = SessionId::new();
        let rows = [Ok(item(&foreign, 0, user("foreign", "private"))?)];
        assert!(project(&session, rows, None, 1).is_err());
        Ok(())
    }
}
