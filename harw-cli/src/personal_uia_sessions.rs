//! Read-only view of the owner's hosted sessions for a device with the
//! separate right to see them. The callers own that right: nothing here knows
//! a grant or a transport, and nothing here can change a session.
//!
//! Only names, states, times and the visible text of both sides are read. A
//! workspace, a model, a tool, a file or the content of an approval never
//! leaves this module, and no ID, title or text enters a log or an error.
//! Sources that cannot be read are errors, never an empty answer.

use std::{
    cmp::Reverse,
    collections::VecDeque,
    fs::File,
    path::{Path, PathBuf},
};

use harw_protocol::{
    HostedState,
    items::{ContentPart, TurnItem},
    uia::{
        ASSISTANT_SESSION_MESSAGES_PAGE, ASSISTANT_SESSION_TEXT_BYTES, ASSISTANT_SESSIONS_PAGE,
        AssistantApprovalNotice, AssistantHistoryRole as Role, AssistantInstanceKey,
        AssistantSessionEvent as Event, AssistantSessionMessage as Message,
        AssistantSessionRow as Row, AssistantSessionScope as Scope, AssistantSessionState as State,
    },
};
use harw_session_host::{
    DurableTranscripts, HostError, ShareMode,
    membership::VerifiedUserMembership,
    record::{HostedSessionRecord, RecordStore},
    replay::TranscriptSource as _,
    uia_catalog::PersonalUiaCatalog,
};
use harw_session_store::{
    ApprovalStore, RecordKind, TranscriptRecord, TranscriptStore, meta, peek_holder, session_part,
};
use harw_types::{ContentDigest, ItemId, SessionId, SystemClock, TenantId};
use jiff::{SignedDuration, Timestamp};

use crate::session_serve_remote::personal_uia::load_profile;

/// Transcripts below the private directory of the remote ingress.
pub(crate) const PRIVATE_SESSIONS: &str = "sessions";
/// Bounds the file, as for the personal conversation.
const TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
/// The lifetime of hosted approvals. The default of the store is shorter and
/// would hide some that still wait.
const APPROVAL_TTL: SignedDuration = SignedDuration::from_hours(24 * 365 * 10);
/// Last position a page can end at, as on the wire.
const MAX_OFFSET: usize = 512;
const NAME_BYTES: usize = 256;

fn unavailable() -> HostError {
    HostError::Storage("Hosted sessions are unavailable".into())
}

fn busy() -> HostError {
    HostError::Busy("The conversation is changing. Try again.".into())
}

/// Where the gateway of this profile keeps the transcripts and approvals of
/// its hosted sessions.
///
/// # Errors
/// An unreadable configuration or an unknown share mode is an error.
pub(crate) fn transcript_root(home: &Path, remote: &Path) -> Result<PathBuf, HostError> {
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
        .map_err(|_| unavailable())?;
    let config =
        harw_config::discover_config(&[home.to_path_buf(), profile]).map_err(|_| unavailable())?;
    match ShareMode::parse(&config.harness.session_listener.share_profile_sessions) {
        Some(ShareMode::Off) => Ok(remote.join(PRIVATE_SESSIONS)),
        Some(ShareMode::Read | ShareMode::Continue) => {
            crate::runtime_entry::profile_sessions_root(home).map_err(|_| unavailable())
        }
        None => Err(unavailable()),
    }
}

/// The conversations of all assistants of this profile, also of those that
/// are paused or not hosted here. None of them is a session to watch.
///
/// # Errors
/// An assistant without a catalog entry is an error, because its conversation
/// is unknown and could not be left out.
pub(crate) fn conversations(
    remote: &File,
    catalog: &PersonalUiaCatalog,
) -> Result<Vec<SessionId>, HostError> {
    let mut found = Vec::new();
    for (key, _) in load_profile(remote)?.entries() {
        let record = catalog.read(key)?.ok_or_else(unavailable)?;
        found.push(record.canonical_session);
    }
    Ok(found)
}

/// Review-only exclusions also cover every assistant's named and archived
/// conversations. Ordinary session viewing keeps its original projection.
pub(crate) fn review_conversations(
    remote: &File,
    catalog: &PersonalUiaCatalog,
) -> Result<Vec<SessionId>, HostError> {
    let mut found = Vec::new();
    let roster = load_profile(remote)?;
    use std::os::fd::AsFd as _;
    let root = harw_fsutil::open_dir_at(
        remote.as_fd(),
        Path::new(crate::personal_uia_provision::STORE),
    )?;
    for (key, slot) in roster.entries() {
        let record = catalog.read(key)?.ok_or_else(unavailable)?;
        let directory = slot.open_root(&root, key)?;
        found.extend(crate::personal_uia_threads::sessions(&directory, &record)?);
        found.push(record.canonical_session);
    }
    Ok(found)
}

/// One page of rows. The next offset exists only after a full page.
pub(crate) struct Page<T> {
    pub(crate) rows: Vec<T>,
    pub(crate) next_offset: Option<u16>,
}

fn page<T>(rows: Vec<T>, offset: u16) -> Page<T> {
    let start = usize::from(offset);
    let end = rows
        .len()
        .min(start.saturating_add(ASSISTANT_SESSIONS_PAGE))
        .min(MAX_OFFSET);
    let more = rows.len() > end;
    let rows: Vec<T> = rows.into_iter().take(end).skip(start).collect();
    let next_offset = (more && rows.len() == ASSISTANT_SESSIONS_PAGE && end < MAX_OFFSET)
        .then(|| u16::try_from(end).ok())
        .flatten();
    Page { rows, next_offset }
}

/// Only already authorized ordinary chats can be counted as unavailable.
#[derive(Default)]
pub(crate) struct ReviewSessions {
    pub(crate) ids: Vec<SessionId>,
    pub(crate) unavailable: u32,
}

pub(crate) struct History {
    /// Newest first.
    pub(crate) rows: Vec<Message>,
    pub(crate) next: Option<u64>,
}

pub(crate) struct Followed {
    /// Oldest first. Empty without the right to read the history.
    pub(crate) rows: Vec<Event>,
    pub(crate) next: u64,
    pub(crate) ended: bool,
    pub(crate) state: State,
    pub(crate) state_at: Timestamp,
}

/// The sessions that one owner may see. Every `checked` is the time the caller
/// took before the call. No returned time is later.
pub(crate) struct Sessions<'a> {
    pub(crate) records: RecordStore,
    /// See [`transcript_root`].
    pub(crate) transcripts: &'a Path,
    /// The epoch of the serving host. None for the local command, which knows
    /// no running host and asks for no state.
    pub(crate) epoch: Option<u64>,
    pub(crate) tenant: &'a TenantId,
    /// See [`conversations`].
    pub(crate) own: Vec<SessionId>,
}

impl Sessions<'_> {
    /// The record of a session this owner may see. A missing session, one of
    /// somebody else, one in an isolated part and the conversation of an
    /// assistant all look the same.
    pub(crate) fn find(
        &self,
        session: &SessionId,
    ) -> Result<Option<HostedSessionRecord>, HostError> {
        let row = match self.records.load(session) {
            Ok(row) => row,
            // No record can have such an ID.
            Err(HostError::Protocol(_)) => None,
            Err(_) => return Err(unavailable()),
        };
        match row {
            Some(row) if self.owns(&row)? => Ok(Some(row)),
            _ => Ok(None),
        }
    }

    /// A record without a tenant belongs to nobody.
    fn owns(&self, row: &HostedSessionRecord) -> Result<bool, HostError> {
        if row.tenant.as_ref() != Some(self.tenant) || self.own.contains(&row.session_id) {
            return Ok(false);
        }
        session_part(self.transcripts, &row.session_id)
            .map(|part| part.is_none())
            .map_err(|_| unavailable())
    }

    /// Every session of the owner inside `scope`. A selected one that is gone
    /// is left out. One that cannot be read is an error.
    fn covered(&self, scope: &Scope) -> Result<Vec<HostedSessionRecord>, HostError> {
        let mut found = Vec::new();
        match scope {
            Scope::All {} => {
                for row in self.records.list().map_err(|_| unavailable())? {
                    if self.owns(&row)? {
                        found.push(row);
                    }
                }
            }
            Scope::Selected { sessions } => {
                for session in sessions {
                    found.extend(self.find(session)?);
                }
            }
        }
        Ok(found)
    }

    // Ordinary projects share the default transcript part. The project key
    // lives in a separate sidecar that can change without advancing the head
    // or the hosted record. Reading a chat does not grant permission to learn
    // from it, even when the owner explicitly granted access to that chat.
    fn review_eligible(
        &self,
        store: &TranscriptStore,
        row: &HostedSessionRecord,
    ) -> Result<bool, HostError> {
        let session = &row.session_id;
        if row.owner_agent.is_some()
            || store
                .catalog_session_purpose(session)
                .map_err(|_| unavailable())?
                .is_some()
        {
            return Ok(false);
        }
        let Some(saved) = meta::load(self.transcripts, session).map_err(|_| unavailable())? else {
            return Ok(true);
        };
        if saved.version != meta::SESSION_META_VERSION || saved.session_id != *session {
            return Err(unavailable());
        }
        Ok(saved.project_key.as_deref().is_none_or(str::is_empty))
    }

    /// Bounded sources for a fresh memory review. The caller must separately
    /// prove both metadata and history rights before entering this method.
    pub(crate) fn review_sessions(
        &self,
        scope: &Scope,
        owner: &dyn Fn(&HostedSessionRecord) -> bool,
    ) -> Result<ReviewSessions, HostError> {
        let store = TranscriptStore::new(self.transcripts);
        let mut rows = self.covered(scope)?;
        rows.sort_by(|a, b| a.session_id.as_str().cmp(b.session_id.as_str()));
        let mut result = ReviewSessions::default();
        for row in rows {
            if !owner(&row) {
                continue;
            }
            match self.review_eligible(&store, &row) {
                Ok(true) => result.ids.push(row.session_id),
                Ok(false) => {}
                // Only this chat's sidecar or purpose is unreadable. Errors
                // checking the grant or enumerating the scope still abort.
                Err(_) => result.unavailable = result.unavailable.saturating_add(1),
            }
        }
        Ok(result)
    }

    /// Complete owner text from one bounded snapshot. This is separate from
    /// display history: long messages are never silently truncated for review.
    /// A failed or changing file returns no texts for the caller to observe.
    pub(crate) fn review_texts(
        &self,
        session: &SessionId,
        limit: usize,
        authorized_owner: &dyn Fn(&HostedSessionRecord) -> bool,
    ) -> Result<Vec<(u64, String)>, HostError> {
        let owner = self.find(session)?.ok_or(HostError::NotFound)?;
        if !authorized_owner(&owner) {
            return Err(HostError::NotFound);
        }
        let store = TranscriptStore::new(self.transcripts);
        if !self.review_eligible(&store, &owner)? {
            return Err(HostError::NotFound);
        }
        let head = harw_session_store::head(&store, session).map_err(|_| unavailable())?;
        if head.next_sequence == 0 {
            return Ok(Vec::new());
        }
        if head.len > TRANSCRIPT_BYTES {
            return Err(unavailable());
        }
        let floor = DurableTranscripts::open(self.transcripts)
            .and_then(|source| source.canonical_floor(session, head.next_sequence))
            .map_err(|_| unavailable())?;
        let mut snapshot = store
            .snapshot_reader(session, TRANSCRIPT_BYTES)
            .map_err(|_| unavailable())?;
        let mut rows = Vec::new();
        let mut next = 0;
        for record in snapshot.by_ref() {
            let record = record.map_err(|_| unavailable())?;
            if record.session_id != *session || record.sequence != next {
                return Err(unavailable());
            }
            next = next.checked_add(1).ok_or_else(unavailable)?;
            if record.sequence < floor
                || record.kind != RecordKind::Item
                || record
                    .payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    != Some("user_message")
            {
                continue;
            }
            let TurnItem::UserMessage(message) =
                serde_json::from_value(record.payload).map_err(|_| unavailable())?
            else {
                continue;
            };
            let text = message
                .content
                .into_iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            // A steering request is stored as user input, including any
            // subsequent lines. It is never a statement from the owner.
            if text.starts_with(harw_session_host::host::session_control::STEER_MARKER) {
                continue;
            }
            if !text.trim().is_empty() && rows.len() < limit {
                rows.push((record.sequence, text));
            }
        }
        if next != head.next_sequence
            || !store
                .snapshot_is_current(session, &snapshot)
                .map_err(|_| unavailable())?
        {
            return Err(busy());
        }
        let after = self.find(session)?.ok_or(HostError::Revoked)?;
        if after != owner || !authorized_owner(&after) || !self.review_eligible(&store, &after)? {
            return Err(busy());
        }
        Ok(rows)
    }

    /// Review-only creator provenance, independent of the right to read a
    /// session. A same-tenant principal is not evidence that these are this
    /// owner's statements. Legacy, imported, forked, rewritten and delegated
    /// histories fail closed. The caller verifies this exact membership now.
    /// Ordinary user items have no per-turn author proof; this proves the
    /// creator binding, never that no other authorized caller appended later.
    pub(crate) fn review_owner(row: &HostedSessionRecord, member: &VerifiedUserMembership) -> bool {
        use harw_types::{ApprovalActor, AuthStrength, IngressSurface, PrincipalKind, TrustZone};
        let principal = format!("device:{}", member.device.as_str());
        if row.tenant.as_ref() != Some(&member.tenant)
            || row.owner_principal != principal
            || !row.fresh_human_origin
            || row.owner_agent.is_some()
            || !row.tool_agents.is_empty()
            || row.manual_cloud_work_receipt.is_some()
            || !row.exact_rewrites.is_empty()
            || member.issued_revision == 0
            || member.key_fingerprint == [0; 32]
        {
            return false;
        }
        let Some(request) = &row.creator_execution else {
            return false;
        };
        let Some(binding) = &request.binding else {
            return false;
        };
        request.approval_actor == (ApprovalActor::Operator { id: principal })
            && binding.kind == PrincipalKind::Human
            && binding.surface == IngressSurface::Gateway
            && binding.device.as_ref() == Some(&member.device)
            && binding.authenticated_node.as_ref() == Some(&member.node)
            && binding.authenticated_key_fingerprint == Some(member.key_fingerprint)
            && binding.zone == TrustZone::Remote
            && binding.strength == AuthStrength::MutualTls
    }

    /// The stored state, or `Unknown` if it cannot be the current one.
    fn state(&self, row: &HostedSessionRecord) -> State {
        let (state, active) = match row.state {
            HostedState::Closed => return State::Closed,
            HostedState::Idle => (State::Idle, false),
            HostedState::Interrupted => (State::Interrupted, false),
            HostedState::Failed => (State::Failed, false),
            HostedState::Running => (State::Running, true),
            HostedState::WaitingForApproval => (State::WaitingForApproval, true),
            HostedState::WaitingForChild => (State::WaitingForChild, true),
            HostedState::Queued { .. } => (State::Queued, true),
        };
        // No turn outlives the host that ran it.
        if active && self.epoch != Some(row.host_epoch) {
            return State::Unknown;
        }
        // Another program works in the session, and its progress is not in the
        // record of this host.
        match peek_holder(self.transcripts, &row.session_id) {
            Ok(None) => state,
            Ok(Some(holder)) if holder.pid == std::process::id() => state,
            Ok(Some(_)) | Err(_) => State::Unknown,
        }
    }

    /// Newest change first. Metadata only.
    pub(crate) fn list(
        &self,
        scope: &Scope,
        offset: u16,
        checked: Timestamp,
    ) -> Result<Page<Row>, HostError> {
        let mut found = self.covered(scope)?;
        found.sort_by(|a, b| {
            (Reverse(a.updated_at), a.session_id.as_str())
                .cmp(&(Reverse(b.updated_at), b.session_id.as_str()))
        });
        let Page { rows, next_offset } = page(found, offset);
        Ok(Page {
            rows: rows.iter().map(|row| self.row(row, checked)).collect(),
            next_offset,
        })
    }

    fn row(&self, row: &HostedSessionRecord, checked: Timestamp) -> Row {
        let updated_at = row.updated_at.min(checked);
        Row {
            session: row.session_id.clone(),
            revision: harw_session_host::host::session_control::session_revision(row.updated_at),
            name: shown(row.title.as_deref()),
            state: self.state(row),
            created_at: (row.created_at <= updated_at).then_some(row.created_at),
            updated_at,
        }
    }

    /// The newest visible messages before the cursor.
    pub(crate) fn history(
        &self,
        session: &SessionId,
        before: Option<u64>,
        checked: Timestamp,
    ) -> Result<History, HostError> {
        self.find(session)?.ok_or(HostError::NotFound)?;
        // One more than a page shows whether an older message exists.
        let mut newest = VecDeque::new();
        self.messages(session, checked, |message| {
            if before.is_none_or(|before| message.sequence < before) {
                if newest.len() > ASSISTANT_SESSION_MESSAGES_PAGE {
                    newest.pop_front();
                }
                newest.push_back(message);
            }
        })?;
        self.find(session)?.ok_or(HostError::Revoked)?;
        let more = newest.len() > ASSISTANT_SESSION_MESSAGES_PAGE;
        let rows: Vec<Message> = newest
            .into_iter()
            .rev()
            .take(ASSISTANT_SESSION_MESSAGES_PAGE)
            .collect();
        let next = rows.last().filter(|_| more).map(|row| row.sequence);
        Ok(History { rows, next })
    }

    /// One read after the cursor. Without `with_text` it is the state alone,
    /// and the transcript stays closed.
    pub(crate) fn follow(
        &self,
        session: &SessionId,
        after: u64,
        with_text: bool,
        checked: Timestamp,
    ) -> Result<Followed, HostError> {
        let before = self.find(session)?.ok_or(HostError::NotFound)?;
        let mut oldest = Vec::new();
        if with_text {
            let head = self.messages(session, checked, |message| {
                if message.sequence > after && oldest.len() <= ASSISTANT_SESSION_MESSAGES_PAGE {
                    oldest.push(message);
                }
            })?;
            if after > head {
                return Err(HostError::Revoked);
            }
        }
        let row = self.find(session)?.ok_or(HostError::Revoked)?;
        let more = oldest.len() > ASSISTANT_SESSION_MESSAGES_PAGE;
        oldest.truncate(ASSISTANT_SESSION_MESSAGES_PAGE);
        Ok(Followed {
            next: oldest.last().map_or(after, |message| message.sequence),
            // Closed before the read, so that no message can be missing.
            ended: !more && before.state == HostedState::Closed && row.state == HostedState::Closed,
            state: self.state(&row),
            state_at: row.updated_at.min(checked),
            rows: oldest
                .into_iter()
                .map(|message| Event::Message { message })
                .collect(),
        })
    }

    /// Pass each visible message of the current conversation to `take`, oldest
    /// first, and return the head on the wire. The sequence there is one higher
    /// than in the transcript, because a follow starts after zero.
    fn messages(
        &self,
        session: &SessionId,
        checked: Timestamp,
        mut take: impl FnMut(Message),
    ) -> Result<u64, HostError> {
        let store = TranscriptStore::new(self.transcripts);
        let stored = harw_session_store::head(&store, session).map_err(|_| unavailable())?;
        let head = stored.next_sequence;
        if head == 0 {
            return Ok(0);
        }
        // The search for the floor has no limit of its own.
        if stored.len > TRANSCRIPT_BYTES {
            return Err(unavailable());
        }
        // Everything below was replaced and is no longer part of it.
        let floor = DurableTranscripts::open(self.transcripts)
            .and_then(|source| source.canonical_floor(session, head))
            .map_err(|error| match error {
                HostError::Storage(detail) if detail == "uncommitted history replacement" => busy(),
                _ => unavailable(),
            })?;
        let mut next = 0;
        let records = store
            .snapshot_reader(session, TRANSCRIPT_BYTES)
            .map_err(|_| unavailable())?;
        for record in records {
            let record = record.map_err(|_| unavailable())?;
            if record.session_id != *session || record.sequence < next {
                return Err(unavailable());
            }
            let sequence = record.sequence.checked_add(1).ok_or_else(unavailable)?;
            next = sequence;
            if record.sequence >= floor
                && record.kind == RecordKind::Item
                && let Some(message) = visible(record, sequence, checked)?
            {
                take(message);
            }
            // Later records are not part of this read.
            if next >= head {
                break;
            }
        }
        // The file was replaced since the head was read.
        if next != head {
            return Err(busy());
        }
        Ok(head)
    }

    /// Which sessions wait for an approval, oldest first. A notice names no
    /// request and answers nothing.
    pub(crate) fn notices(
        &self,
        instance: &AssistantInstanceKey,
        scope: &Scope,
        offset: u16,
        checked: Timestamp,
    ) -> Result<Page<AssistantApprovalNotice>, HostError> {
        let approvals = ApprovalStore::with_ttl(self.transcripts, APPROVAL_TTL);
        let mut found = Vec::new();
        for row in self.covered(scope)? {
            if self.state(&row) != State::WaitingForApproval {
                continue;
            }
            let session = &row.session_id;
            let pending = approvals
                .pending_for_session(session, &SystemClock)
                .map_err(|_| unavailable())?;
            for record in &pending {
                found.push(AssistantApprovalNotice {
                    notice: notice(instance, session, Some(&record.request), None)?,
                    session: session.clone(),
                    requested_at: record.issued_at.min(checked),
                });
            }
            if pending.is_empty() {
                found.push(AssistantApprovalNotice {
                    notice: notice(instance, session, None, Some(row.updated_at))?,
                    session: session.clone(),
                    requested_at: row.updated_at.min(checked),
                });
            }
        }
        found.sort_by(|a, b| (a.requested_at, &a.notice).cmp(&(b.requested_at, &b.notice)));
        Ok(page(found, offset))
    }
}

/// A stable handle that does not reveal the request it stands for.
fn notice(
    instance: &AssistantInstanceKey,
    session: &SessionId,
    request: Option<&ItemId>,
    updated_at: Option<Timestamp>,
) -> Result<String, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.session-approval-notice/v1",
        instance,
        session,
        request,
        updated_at,
    ))
    .map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&bytes).to_string())
}

/// The same limits as on the wire. Another title is left out, never changed.
fn shown(title: Option<&str>) -> Option<String> {
    title
        .filter(|text| {
            !text.is_empty()
                && text.len() <= NAME_BYTES
                && text.trim() == *text
                && !text.chars().any(|ch| {
                    ch.is_control()
                        || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}'
                            | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
                })
        })
        .map(str::to_owned)
}

/// The text of the owner or the agent. Tool calls, results, reasoning, files,
/// images and errors are no message.
fn visible(
    record: TranscriptRecord,
    sequence: u64,
    checked: Timestamp,
) -> Result<Option<Message>, HostError> {
    let kind = record
        .payload
        .get("type")
        .and_then(serde_json::Value::as_str);
    if !matches!(kind, Some("user_message" | "assistant_message")) {
        return Ok(None);
    }
    let item: TurnItem = serde_json::from_value(record.payload).map_err(|_| unavailable())?;
    let (role, content) = match item {
        TurnItem::UserMessage(message) => (Role::User, message.content),
        TurnItem::AssistantMessage(message) => (Role::Assistant, message.content),
        _ => return Ok(None),
    };
    let mut text = content
        .into_iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } if !text.is_empty() => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Ok(None);
    }
    let truncated = text.len() > ASSISTANT_SESSION_TEXT_BYTES;
    if truncated {
        let mut end = ASSISTANT_SESSION_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Ok(Some(Message {
        sequence,
        at: Some(record.recorded_at).filter(|at| *at <= checked),
        role,
        text,
        truncated,
    }))
}

/// A host with stored sessions, also for the tests of the review provider.
#[cfg(test)]
pub(crate) mod fixture {
    use harw_session_store::ApprovalRecord;
    use harw_types::{ApprovalActor, ThreadRef, ToolCallId};
    use serde_json::{Value, json};

    use super::*;

    pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// The epoch of the host that serves the fixture.
    pub(crate) const EPOCH: u64 = 4;

    pub(crate) struct Host {
        pub(crate) temp: tempfile::TempDir,
        pub(crate) transcripts: PathBuf,
        pub(crate) tenant: TenantId,
        pub(crate) own: Vec<SessionId>,
    }

    pub(crate) fn id(session: &str) -> TestResult<SessionId> {
        Ok(SessionId::try_from_str(session)?)
    }

    pub(crate) fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    pub(crate) fn text(kind: &str, text: &str) -> Value {
        json!({"type": kind, "id": "item", "content": [{"type": "text", "text": text}]})
    }

    impl Host {
        pub(crate) fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let transcripts = temp.path().join(PRIVATE_SESSIONS);
            std::fs::create_dir_all(&transcripts)?;
            Ok(Self {
                temp,
                transcripts,
                tenant: TenantId::try_from_str("acme")?,
                own: Vec::new(),
            })
        }

        pub(crate) fn records(&self) -> RecordStore {
            RecordStore::new(&self.temp.path().join("host"))
        }

        pub(crate) fn sessions(&self) -> Sessions<'_> {
            Sessions {
                records: self.records(),
                transcripts: &self.transcripts,
                epoch: Some(EPOCH),
                tenant: &self.tenant,
                own: self.own.clone(),
            }
        }

        /// Store a session of the owner, changed by `edit`.
        pub(crate) fn save(
            &self,
            session: &str,
            state: HostedState,
            edit: impl FnOnce(&mut HostedSessionRecord),
        ) -> TestResult {
            let mut row = HostedSessionRecord {
                session_id: id(session)?,
                tenant: Some(self.tenant.clone()),
                owner_principal: "uid:fixture".into(),
                fresh_human_origin: true,
                creator_execution: None,
                manual_cloud_work_receipt: None,
                exact_rewrites: Vec::new(),
                workspace: Some("private-workspace".into()),
                title: Some("Release notes".into()),
                created_at: at(1000)?,
                updated_at: at(2000)?,
                state,
                host_epoch: EPOCH,
                generation: 1,
                owner_agent: None,
                tool_agents: Vec::new(),
                agent: None,
            };
            edit(&mut row);
            Ok(self.records().save(&row)?)
        }

        pub(crate) fn append(
            &self,
            session: &str,
            sequence: u64,
            kind: RecordKind,
            payload: Value,
        ) -> TestResult {
            let record = TranscriptRecord::new(
                id(session)?,
                ThreadRef::from_str("root"),
                sequence,
                at(1500)?,
                kind,
                payload,
            );
            Ok(TranscriptStore::new(&self.transcripts).append(&record)?)
        }

        pub(crate) fn ask(&self, session: &str, request: &str, issued_at: Timestamp) -> TestResult {
            let record = ApprovalRecord {
                request: ItemId::try_from_str(request)?,
                session: id(session)?,
                call_id: ToolCallId::try_from_str("call")?,
                actor: ApprovalActor::Operator { id: "owner".into() },
                issued_at,
                tenant: Some(self.tenant.clone()),
            };
            Ok(ApprovalStore::with_ttl(&self.transcripts, APPROVAL_TTL).issue(&record)?)
        }

        pub(crate) fn damage_transcript(&self, session: &str) -> TestResult {
            let path = TranscriptStore::new(&self.transcripts).transcript_path(&id(session)?)?;
            Ok(std::fs::write(path, b"{\"damaged\"\n")?)
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_session_store::{PartId, bind_session, lease_path};
    use serde_json::json;

    use super::{
        fixture::{EPOCH, Host, TestResult, at, id, text},
        *,
    };

    const ALL: Scope = Scope::All {};

    fn selected(sessions: &[&str]) -> TestResult<Scope> {
        Ok(Scope::Selected {
            sessions: sessions
                .iter()
                .map(|session| id(session))
                .collect::<TestResult<_>>()?,
        })
    }

    fn listed(host: &Host, scope: &Scope) -> TestResult<Vec<String>> {
        let page = host.sessions().list(scope, 0, at(9000)?)?;
        Ok(page
            .rows
            .iter()
            .map(|row| row.session.as_str().to_owned())
            .collect())
    }

    fn instance() -> TestResult<AssistantInstanceKey> {
        Ok(serde_json::from_value(json!({
            "scope": {
                "issuer": "issuer",
                "issuer_key_fingerprint": vec![1_u8; 32],
                "tenant": "acme",
                "user_id": "account",
            },
            "instance_id": "one",
        }))?)
    }

    #[test]
    fn an_assistant_without_a_catalog_entry_is_an_error() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::session_serve_remote::personal_uia::CONFIG_FILE;

        let temp = tempfile::tempdir()?;
        let remote = File::open(temp.path())?;
        let directory = temp.path().join("catalog");
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        let catalog = PersonalUiaCatalog::open(&directory)?;
        assert!(conversations(&remote, &catalog)?.is_empty());

        let key = instance()?;
        let config = temp.path().join(CONFIG_FILE);
        let selected = json!({"version": 1, "owner": key.scope, "instance": key.instance_id});
        std::fs::write(&config, serde_json::to_vec(&selected)?)?;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))?;
        assert_eq!(conversations(&remote, &catalog).err(), Some(unavailable()));

        let record = serde_json::from_value(json!({
            "instance": key,
            "coordinator_node": "host",
            "coordinator_key": vec![1_u8; 32],
            "canonical_session": "conversation",
            "definition": {
                "id": "fixture.agent.personal@1",
                "revision": 1,
                "digest": "ab".repeat(32),
            },
            "config_revision": 1,
        }))?;
        catalog.compare_and_set(None, &record)?;
        assert_eq!(conversations(&remote, &catalog)?, [id("conversation")?]);
        Ok(())
    }

    #[test]
    fn only_ordinary_sessions_of_the_owner_are_seen() -> TestResult {
        let mut host = Host::new()?;
        host.own.push(id("conversation")?);
        let other = TenantId::try_from_str("other")?;
        host.save("older", HostedState::Idle, |_| {})?;
        let newer = at(3000)?;
        host.save("newer", HostedState::Idle, |row| row.updated_at = newer)?;
        host.save("foreign", HostedState::Idle, |row| row.tenant = Some(other))?;
        host.save("nobody", HostedState::Idle, |row| row.tenant = None)?;
        host.save("conversation", HostedState::Idle, |_| {})?;
        host.save("isolated", HostedState::Idle, |_| {})?;
        bind_session(
            &host.transcripts,
            &id("isolated")?,
            &PartId::parse(&"a".repeat(64))?,
        )?;

        assert_eq!(listed(&host, &ALL)?, ["newer", "older"]);
        let hidden = [
            "foreign",
            "nobody",
            "conversation",
            "isolated",
            "missing",
            "../older",
        ];
        for session in hidden {
            assert!(host.sessions().find(&id(session)?)?.is_none(), "{session}");
            assert!(listed(&host, &selected(&[session])?)?.is_empty());
            assert!(matches!(
                host.sessions().history(&id(session)?, None, newer),
                Err(HostError::NotFound)
            ));
            assert!(matches!(
                host.sessions().follow(&id(session)?, 0, true, newer),
                Err(HostError::NotFound)
            ));
        }
        assert_eq!(listed(&host, &selected(&["older", "missing"])?)?, ["older"]);

        // A selected record that cannot be read is no missing one.
        std::fs::write(host.records().root().join("older.json"), b"{")?;
        let error = host
            .sessions()
            .list(&selected(&["older"])?, 0, newer)
            .err()
            .ok_or("a damaged record was left out")?;
        assert_eq!(error, unavailable());
        Ok(())
    }

    #[test]
    fn rows_hold_metadata_only_and_no_later_time() -> TestResult {
        let host = Host::new()?;
        host.save("named", HostedState::Idle, |_| {})?;
        host.save("odd", HostedState::Idle, |row| {
            row.title = Some("two\nlines".into());
        })?;
        let checked = at(1200)?;
        let rows = host.sessions().list(&ALL, 0, checked)?.rows;
        let shown = serde_json::to_string(&rows)?;
        for private in ["workspace", "acme", "uid:", "two"] {
            assert!(!shown.contains(private), "{private}");
        }
        let names: Vec<_> = rows.iter().map(|row| row.name.as_deref()).collect();
        assert_eq!(names, [Some("Release notes"), None]);
        assert!(rows.iter().all(|row| row.updated_at == checked
            && row.created_at.is_some()
            && row.revision == 2_000_000));
        let early = host.sessions().list(&ALL, 0, at(10)?)?.rows;
        assert!(early.iter().all(|row| row.created_at.is_none()));

        for title in ["", " ", " a", "a\u{202e}b", &"a".repeat(NAME_BYTES + 1)] {
            assert!(super::shown(Some(title)).is_none());
        }
        Ok(())
    }

    #[test]
    fn a_state_that_cannot_be_proven_is_unknown() -> TestResult {
        let host = Host::new()?;
        let state = |session: &str| -> TestResult<State> {
            let row = host.sessions().find(&id(session)?)?.ok_or("record")?;
            Ok(host.sessions().state(&row))
        };
        for (state_now, current, earlier) in [
            (HostedState::Running, State::Running, State::Unknown),
            (
                HostedState::WaitingForApproval,
                State::WaitingForApproval,
                State::Unknown,
            ),
            (
                HostedState::WaitingForChild,
                State::WaitingForChild,
                State::Unknown,
            ),
            (
                HostedState::Queued { depth: 2 },
                State::Queued,
                State::Unknown,
            ),
            (HostedState::Idle, State::Idle, State::Idle),
            (HostedState::Failed, State::Failed, State::Failed),
            (
                HostedState::Interrupted,
                State::Interrupted,
                State::Interrupted,
            ),
            (HostedState::Closed, State::Closed, State::Closed),
        ] {
            host.save("s1", state_now.clone(), |_| {})?;
            assert_eq!(state("s1")?, current);
            host.save("s1", state_now, |row| row.host_epoch = EPOCH - 1)?;
            assert_eq!(state("s1")?, earlier);
        }

        // Another holder writes the session, so an idle record proves nothing.
        host.save("s1", HostedState::Idle, |_| {})?;
        let lease = File::create(lease_path(&host.transcripts, &id("s1")?)?)?;
        lease.lock()?;
        assert_eq!(state("s1")?, State::Unknown);
        host.save("s1", HostedState::Closed, |_| {})?;
        assert_eq!(state("s1")?, State::Closed);
        Ok(())
    }

    /// Twelve visible messages between records that are none.
    fn conversation(host: &Host) -> TestResult<Vec<u64>> {
        let mut visible = Vec::new();
        for sequence in 0..36_u64 {
            let (kind, payload) = match sequence % 6 {
                0 => (RecordKind::Item, text("user_message", "question")),
                1 => (RecordKind::Item, text("reasoning", "secret thought")),
                2 => (RecordKind::ToolCall, json!({"secret": "call"})),
                3 => (RecordKind::Item, text("tool_result", "secret result")),
                4 => (RecordKind::Item, text("assistant_message", "answer")),
                _ => (
                    RecordKind::Item,
                    json!({"type": "assistant_message", "id": "item", "content": []}),
                ),
            };
            if matches!(sequence % 6, 0 | 4) {
                visible.push(sequence + 1);
            }
            host.append("s1", sequence, kind, payload)?;
        }
        Ok(visible)
    }

    fn review_identity() -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: TenantId::try_from_str("acme")?,
            device: harw_types::DeviceId::try_from_str("phone")?,
            node: harw_types::NodeId::try_from_str("phone-node")?,
            key_fingerprint: [7; 32],
            issued_revision: 1,
        })
    }

    fn bind_review_creator(row: &mut HostedSessionRecord, member: &VerifiedUserMembership) {
        use harw_types::{
            ApprovalActor, AuthStrength, IngressSurface, PermissionTier, PrincipalKind, TrustZone,
        };
        let principal = format!("device:{}", member.device.as_str());
        row.owner_principal = principal.clone();
        row.creator_execution = Some(harw_session_host::record::CreatorExecutionRequest {
            maximum_tier: PermissionTier::Owner,
            approval_actor: ApprovalActor::Operator { id: principal },
            binding: Some(harw_session_host::record::CreatorExecutionBinding {
                kind: PrincipalKind::Human,
                surface: IngressSurface::Gateway,
                device: Some(member.device.clone()),
                authenticated_node: Some(member.node.clone()),
                authenticated_key_fingerprint: Some(member.key_fingerprint),
                zone: TrustZone::Remote,
                strength: AuthStrength::MutualTls,
            }),
        });
    }

    #[test]
    fn memory_review_requires_exact_verified_creator_provenance() -> TestResult {
        let host = Host::new()?;
        let member = review_identity()?;
        host.save("owned", HostedState::Closed, |row| {
            bind_review_creator(row, &member)
        })?;
        let original = host.records().load(&id("owned")?)?.ok_or("record")?;
        assert!(Sessions::review_owner(&original, &member));
        let changes: Vec<Box<dyn Fn(&mut HostedSessionRecord)>> = vec![
            Box::new(|r| r.owner_principal = "device:another-user".into()),
            Box::new(|r| r.fresh_human_origin = false),
            Box::new(|r| r.creator_execution = None),
            Box::new(|r| r.creator_execution.as_mut().unwrap().binding = None),
            Box::new(|r| {
                r.creator_execution
                    .as_mut()
                    .unwrap()
                    .binding
                    .as_mut()
                    .unwrap()
                    .authenticated_key_fingerprint = Some([8; 32])
            }),
            Box::new(|r| {
                r.creator_execution
                    .as_mut()
                    .unwrap()
                    .binding
                    .as_mut()
                    .unwrap()
                    .authenticated_node =
                    Some(harw_types::NodeId::try_from_str("another-node").unwrap())
            }),
            Box::new(|r| r.owner_agent = Some("agent".into())),
            Box::new(|r| r.tool_agents.push("shared-agent".into())),
            Box::new(|r| r.manual_cloud_work_receipt = Some("manual".into())),
        ];
        for change in changes {
            let mut row = original.clone();
            change(&mut row);
            assert!(!Sessions::review_owner(&row, &member));
        }
        Ok(())
    }

    #[test]
    fn ordinary_read_rights_do_not_make_foreign_statements_owner_memory() -> TestResult {
        let host = Host::new()?;
        let member = review_identity()?;
        host.save("owned", HostedState::Closed, |row| {
            bind_review_creator(row, &member)
        })?;
        host.save("foreign", HostedState::Closed, |row| {
            row.owner_principal = "device:foreign".into()
        })?;
        host.append(
            "owned",
            0,
            RecordKind::Item,
            text("user_message", "My preference"),
        )?;
        host.append(
            "foreign",
            0,
            RecordKind::Item,
            text("user_message", "Another person's preference"),
        )?;
        let owner = |row: &HostedSessionRecord| Sessions::review_owner(row, &member);
        assert_eq!(
            host.sessions().review_sessions(&ALL, &owner)?.ids,
            vec![id("owned")?]
        );
        assert_eq!(
            host.sessions()
                .review_texts(&id("owned")?, usize::MAX, &owner)?
                .len(),
            1
        );
        assert!(
            host.sessions()
                .review_texts(&id("foreign")?, usize::MAX, &owner)
                .is_err()
        );
        // Ordinary viewing keeps its existing tenant-scoped behavior.
        assert!(host.sessions().find(&id("foreign")?)?.is_some());
        assert_eq!(
            host.sessions()
                .history(&id("foreign")?, None, at(9000)?)?
                .rows
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn memory_review_reads_only_complete_owner_texts() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Closed, |_| {})?;
        conversation(&host)?;
        let rows = host.sessions().review_texts(&id("s1")?, 2, &|_| true)?;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(_, text)| text == "question"));
        let long = "a".repeat(ASSISTANT_SESSION_TEXT_BYTES + 1);
        host.save("long", HostedState::Closed, |_| {})?;
        host.append("long", 0, RecordKind::Item, text("user_message", &long))?;
        assert_eq!(
            host.sessions().review_texts(&id("long")?, 2, &|_| true)?[0].1,
            long
        );
        host.append(
            "long",
            1,
            RecordKind::Item,
            text("user_message", "[harw-assistant] Follow up.\nI prefer tea."),
        )?;
        assert_eq!(
            host.sessions()
                .review_texts(&id("long")?, 2, &|_| true)?
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn memory_review_respects_scope_and_excludes_agent_sessions() -> TestResult {
        let host = Host::new()?;
        host.save("owner", HostedState::Closed, |_| {})?;
        host.save("agent", HostedState::Closed, |row| {
            row.owner_agent = Some("internal".into())
        })?;
        let selected = Scope::Selected {
            sessions: vec![id("owner")?],
        };
        assert_eq!(
            host.sessions().review_sessions(&selected, &|_| true)?.ids,
            vec![id("owner")?]
        );
        assert_eq!(
            host.sessions()
                .review_sessions(&Scope::All {}, &|_| true)?
                .ids,
            vec![id("owner")?]
        );
        Ok(())
    }

    #[test]
    fn memory_review_skips_ordinary_projects_even_when_selected() -> TestResult {
        let host = Host::new()?;
        for chat in ["general", "project"] {
            host.save(chat, HostedState::Closed, |_| {})?;
            host.append(
                chat,
                0,
                RecordKind::Item,
                text("user_message", "I prefer tea."),
            )?;
        }
        let project = id("project")?;
        let sessions = host.sessions();
        let both = selected(&["general", "project"])?;
        assert_eq!(sessions.review_sessions(&both, &|_| true)?.ids.len(), 2);
        meta::set_project(&host.transcripts, &project, None, None, Some("ordinary"))?;
        assert!(session_part(&host.transcripts, &project)?.is_none());
        assert!(sessions.find(&project)?.is_some());
        for scope in [&ALL, &both] {
            let review = sessions.review_sessions(scope, &|_| true)?;
            assert_eq!(review.ids, [id("general")?]);
            assert_eq!(review.unavailable, 0);
        }
        assert!(matches!(
            sessions.review_texts(&project, 1, &|_| true),
            Err(HostError::NotFound)
        ));
        Ok(())
    }

    #[test]
    fn memory_review_rechecks_project_membership_after_reading() -> TestResult {
        let host = Host::new()?;
        host.save("chat", HostedState::Closed, |_| {})?;
        host.append(
            "chat",
            0,
            RecordKind::Item,
            text("user_message", "I prefer tea."),
        )?;
        let chat = id("chat")?;
        let first = std::cell::Cell::new(true);
        let outcome = host.sessions().review_texts(&chat, 1, &|_| {
            // Move the chat on the final owner check, without changing its transcript.
            first.replace(false)
                || meta::set_project(&host.transcripts, &chat, None, None, Some("moved")).is_ok()
        });
        assert_eq!(
            meta::load(&host.transcripts, &chat)?
                .and_then(|m| m.project_key)
                .as_deref(),
            Some("moved")
        );
        assert!(matches!(outcome, Err(HostError::Busy(_))));
        Ok(())
    }

    #[test]
    fn memory_review_never_treats_invalid_metadata_as_an_unassigned_chat() -> TestResult {
        let host = Host::new()?;
        host.save("chat", HostedState::Idle, |_| {})?;
        let chat = id("chat")?;
        let mut saved = meta::set_project(&host.transcripts, &chat, None, None, None)?;
        saved.version += 1;
        meta::save(&host.transcripts, &saved)?;
        let sessions = host.sessions();
        let unsupported = sessions.review_sessions(&ALL, &|_| true)?;
        assert!(unsupported.ids.is_empty());
        assert_eq!(unsupported.unavailable, 1);
        let hidden = sessions.review_sessions(&ALL, &|_| false)?;
        assert_eq!(hidden.unavailable, 0);
        host.save("intact", HostedState::Closed, |_| {})?;
        std::fs::write(meta::meta_path(&host.transcripts, &chat), b"{")?;
        let damaged = sessions.review_sessions(&ALL, &|_| true)?;
        assert_eq!(damaged.ids, [id("intact")?]);
        assert_eq!(damaged.unavailable, 1);
        assert!(sessions.review_texts(&chat, 1, &|_| true).is_err());
        Ok(())
    }

    #[test]
    fn history_and_follow_read_every_visible_message_once() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Closed, |_| {})?;
        let visible = conversation(&host)?;
        let (s1, checked) = (id("s1")?, at(9000)?);

        let mut found = Vec::new();
        let mut before = None;
        loop {
            let page = host.sessions().history(&s1, before, checked)?;
            assert!(page.rows.len() <= ASSISTANT_SESSION_MESSAGES_PAGE);
            assert!(!serde_json::to_string(&page.rows)?.contains("secret"));
            found.extend(page.rows.iter().map(|row| row.sequence));
            let Some(next) = page.next else { break };
            before = Some(next);
        }
        found.reverse();
        assert_eq!(found, visible);

        let mut found = Vec::new();
        let mut after = 0;
        loop {
            let page = host.sessions().follow(&s1, after, true, checked)?;
            assert!(!serde_json::to_string(&page.rows)?.contains("secret"));
            found.extend(page.rows.iter().map(Event::sequence));
            after = page.next;
            assert!(page.state == State::Closed && page.state_at == at(2000)?);
            if page.ended {
                break;
            }
            assert_eq!(page.rows.len(), ASSISTANT_SESSION_MESSAGES_PAGE);
        }
        assert_eq!(found, visible);

        // The end stays readable, but a cursor beyond it belongs to no read.
        assert!(host.sessions().follow(&s1, 36, true, checked)?.ended);
        assert!(matches!(
            host.sessions().follow(&s1, 37, true, checked),
            Err(HostError::Revoked)
        ));
        // Work in progress never ends.
        host.save("s1", HostedState::Running, |_| {})?;
        assert!(!host.sessions().follow(&s1, 36, true, checked)?.ended);
        Ok(())
    }

    #[test]
    fn without_the_history_a_follow_never_opens_the_transcript() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Running, |_| {})?;
        host.damage_transcript("s1")?;
        let (s1, checked) = (id("s1")?, at(1800)?);
        let followed = host.sessions().follow(&s1, 99, false, checked)?;
        assert!(followed.rows.is_empty() && !followed.ended);
        assert_eq!((followed.next, followed.state), (99, State::Running));
        assert_eq!(followed.state_at, checked);
        // What needs the damaged transcript fails and is not empty.
        assert!(host.sessions().follow(&s1, 0, true, checked).is_err());
        assert!(host.sessions().history(&s1, None, checked).is_err());

        // A session without any message is empty.
        host.save("s2", HostedState::Idle, |_| {})?;
        let history = host.sessions().history(&id("s2")?, None, checked)?;
        assert!(history.rows.is_empty() && history.next.is_none());
        Ok(())
    }

    #[test]
    fn long_text_is_cut_between_characters() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        let long = format!("a{}", "ä".repeat(ASSISTANT_SESSION_TEXT_BYTES));
        host.append("s1", 0, RecordKind::Item, text("user_message", &long))?;
        let row = |checked| -> TestResult<Message> {
            let mut rows = host.sessions().history(&id("s1")?, None, checked)?.rows;
            rows.pop().ok_or_else(|| "message".into())
        };
        let message = row(at(9000)?)?;
        assert!(message.truncated && long.starts_with(&message.text));
        assert_eq!(message.text.len(), ASSISTANT_SESSION_TEXT_BYTES - 1);
        assert_eq!(message.at, Some(at(1500)?));
        // A capture time after the check is not reported.
        assert!(row(at(1499)?)?.at.is_none());
        Ok(())
    }

    #[test]
    fn replaced_messages_are_gone_and_an_open_replacement_is_busy() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        let marker = |name: &str| json!({"marker": name, "item_count": 1});
        host.append("s1", 0, RecordKind::Item, text("user_message", "old"))?;
        host.append(
            "s1",
            1,
            RecordKind::Lifecycle,
            marker("history_replace_started"),
        )?;
        let (s1, checked) = (id("s1")?, at(9000)?);
        assert!(matches!(
            host.sessions().history(&s1, None, checked),
            Err(HostError::Busy(_))
        ));
        host.append("s1", 2, RecordKind::Item, text("user_message", "new"))?;
        host.append("s1", 3, RecordKind::Lifecycle, marker("history_replaced"))?;
        let rows = host.sessions().history(&s1, None, checked)?.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].sequence, rows[0].text.as_str()), (3, "new"));
        let followed = host.sessions().follow(&s1, 0, true, checked)?;
        assert_eq!((followed.rows.len(), followed.next), (1, 3));
        Ok(())
    }

    #[test]
    fn a_notice_only_says_which_session_waits() -> TestResult {
        let host = Host::new()?;
        // Recent times, because an approval expires after years.
        let checked = Timestamp::now();
        let ago = |seconds| checked.checked_sub(SignedDuration::from_secs(seconds));
        let (first, second) = (ago(20)?, ago(10)?);
        let waiting = HostedState::WaitingForApproval;
        host.save("s1", waiting.clone(), |_| {})?;
        host.ask("s1", "request-one", second)?;
        host.ask("s1", "request-two", first)?;
        // The approval of this one has no record here.
        host.save("s2", waiting.clone(), |_| {})?;
        // Neither a running session nor one of an earlier host waits.
        host.save("s3", HostedState::Running, |_| {})?;
        host.ask("s3", "request-three", first)?;
        host.save("s4", waiting, |row| row.host_epoch = EPOCH - 1)?;
        host.ask("s4", "request-four", first)?;

        let notices = |scope: &Scope| -> TestResult<Vec<AssistantApprovalNotice>> {
            let page = host.sessions().notices(&instance()?, scope, 0, checked)?;
            assert!(page.next_offset.is_none());
            Ok(page.rows)
        };
        let rows = notices(&ALL)?;
        let found: Vec<_> = rows
            .iter()
            .map(|row| (row.session.as_str(), row.requested_at))
            .collect();
        assert_eq!(found, [("s2", at(2000)?), ("s1", first), ("s1", second)]);
        assert!(!serde_json::to_string(&rows)?.contains("request-"));
        // The same approval keeps its token.
        assert!(notices(&ALL)? == rows);
        assert_eq!(notices(&selected(&["s2", "s3"])?)?.len(), 1);

        let damaged = host.transcripts.join("approvals/s1/broken.pending.json");
        std::fs::write(damaged, b"{")?;
        assert!(notices(&ALL).is_err());
        assert_eq!(notices(&selected(&["s2"])?)?.len(), 1);
        Ok(())
    }

    #[test]
    fn pages_join_and_end_at_the_last_position() {
        let mut offset = 0;
        let mut found = Vec::new();
        loop {
            let Page { rows, next_offset } = page((0..45).collect::<Vec<_>>(), offset);
            found.extend(rows);
            let Some(next) = next_offset else { break };
            assert_eq!(usize::from(next), found.len());
            offset = next;
        }
        assert_eq!(found, (0..45).collect::<Vec<_>>());

        let exact = page(vec![0; ASSISTANT_SESSIONS_PAGE], 0);
        assert!(exact.next_offset.is_none());
        let last = page(vec![0; 600], 500);
        assert_eq!((last.rows.len(), last.next_offset), (12, None));
        assert!(page(vec![0; 600], 512).rows.is_empty());
    }
}
