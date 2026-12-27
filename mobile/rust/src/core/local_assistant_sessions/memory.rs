//! Streams ordinary phone transcripts through the local memory suggestion pass.

use std::{path::Path, sync::Arc};

use harw_memory::chat_review::ChatReview;
use harw_protocol::{
    items::{ContentPart, UserMessageItem},
    project_memory::ProjectMemoryState,
    session_wire::{PageParams, SessionRow, SessionRowPurpose},
};
use harw_session_host::{DurableTranscripts, record::RecordStore, replay::TranscriptSource};
use harw_session_store::{RecordKind, TranscriptRecord, TranscriptStore, head, meta, session_part};
use harw_types::SessionId;

use super::{
    LocalAssistantSessionAccess, MobileCore, MobileError, MobileLocalMemoryPage,
    MobileLocalReviewSource, chat_review, is_local, link_supports_projects,
};
use crate::home::AppHome;

const CHAT_PAGE_SIZE: u32 = 8;
const MAX_QUICK_SOURCES: usize = 24;
const MAX_BROAD_SOURCES: usize = 96;
const BROAD_CURSOR_PREFIX: &str = "broader\n";

impl MobileCore {
    pub(super) fn scan_local_memory_page(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
        cursor: Option<String>,
        uia_id: String,
        saved: Vec<String>,
        broader: bool,
    ) -> Result<MobileLocalMemoryPage, MobileError> {
        let link = access.link.upgrade().ok_or(MobileError::Disconnected)?;
        if !is_local(&self.shared.state(), &link) {
            return Err(MobileError::Disconnected);
        }
        let home = link
            .backend
            .local_home
            .as_ref()
            .filter(|_| link_supports_projects(&link))
            .cloned()
            .ok_or_else(|| MobileError::Denied {
                detail: "The on-device host does not offer a scoped chat history".into(),
            })?;
        let revision = crate::uia::memory_review_revision(&home, &uia_id)?;
        let mode = if broader { BROAD_CURSOR_PREFIX } else { "" };
        let cursor_scope = format!("{mode}{}\n{uia_id}\n{revision}\n", link.overview_id);
        let cursor = cursor
            .map(|cursor| unbind_cursor(&cursor_scope, &cursor).map(str::to_owned))
            .transpose()?;
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let page = link
                .list_request(link.backend.port().page(PageParams {
                    project_key: Some(String::new()),
                    include_archived: true,
                    limit: Some(CHAT_PAGE_SIZE),
                    cursor,
                    ..PageParams::default()
                }))
                .await?;
            tokio::task::spawn_blocking(move || {
                let current = || {
                    !access
                        .stop_review
                        .load(std::sync::atomic::Ordering::Acquire)
                        && !link.stop.is_cancelled()
                        && is_local(&shared.state(), &link)
                };
                let check_target = || {
                    if !current() || !same_profile(&home) {
                        return Err(MobileError::Disconnected);
                    }
                    if crate::uia::memory_review_revision(&home, &uia_id)? != revision {
                        return Err(MobileError::Revoked);
                    }
                    Ok(())
                };
                check_target()?;
                let config = home.local_host_config();
                let sessions_root = config.sessions_root();
                let records = RecordStore::new(&config.host_state_dir());
                let store = TranscriptStore::new(&sessions_root);
                let source =
                    DurableTranscripts::open(&sessions_root).map_err(|_| MobileError::Session {
                        detail: "The on-device chat history could not be opened".into(),
                    })?;
                let mut result = MobileLocalMemoryPage {
                    revision: Some(revision.clone()),
                    next_cursor: page
                        .next_cursor
                        .map(|cursor| format!("{cursor_scope}{cursor}")),
                    ..MobileLocalMemoryPage::default()
                };
                let mut excerpts = Vec::new();
                for row in page.sessions {
                    if !current() {
                        return Err(MobileError::Disconnected);
                    }
                    let id = &row.session_id;
                    if !ordinary_row(&row)
                        || !eligible(&home, &uia_id, &sessions_root, &records, &store, id)
                    {
                        result.skipped += 1;
                        continue;
                    }
                    let before = review_source(&store, id);
                    let Some(review) =
                        read_chat(&store, &source, id, chat_review(&saved, broader), &current)
                    else {
                        result.skipped += 1;
                        result.limited = true;
                        continue;
                    };
                    if review.suppressed()
                        || !eligible(&home, &uia_id, &sessions_root, &records, &store, id)
                    {
                        result.skipped += 1;
                        continue;
                    }
                    result.scanned += 1;
                    result.limited |= review.limited();
                    result
                        .existing_keys
                        .extend(review.existing().map(str::to_owned));
                    let suggestions = review.finish();
                    if !suggestions.is_empty() {
                        let witness = before
                            .filter(|stamp| review_source(&store, id).as_ref() == Some(stamp))
                            .ok_or(MobileError::Revoked)?;
                        excerpts.extend(
                            suggestions
                                .into_iter()
                                .enumerate()
                                .map(|(rank, text)| (rank, text, witness.clone())),
                        );
                    }
                }
                result.existing_keys.sort_unstable();
                result.existing_keys.dedup();
                // Interleave the strongest statements of each chat so that
                // one large transcript cannot consume the entire model input.
                excerpts.sort_by_key(|(rank, _, _)| *rank);
                for (_, text, witness) in excerpts {
                    if !result.suggestions.contains(&text) {
                        if broader && result.suggestions.len() == MAX_BROAD_SOURCES {
                            result.limited = true;
                            break;
                        }
                        result.suggestions.push(text);
                        result.sources.push(witness);
                    }
                }
                check_target()?;
                Ok(result)
            })
            .await
            .map_err(|_| MobileError::Internal {
                detail: "The on-device chat review stopped".into(),
            })?
        })
    }
}

fn unbind_cursor<'a>(scope: &str, cursor: &'a str) -> Result<&'a str, MobileError> {
    cursor
        .strip_prefix(scope)
        .filter(|cursor| !cursor.is_empty())
        .ok_or(MobileError::Revoked)
}

fn same_profile(home: &AppHome) -> bool {
    let profile = harw_home::active_profile_name(home.home());
    harw_home::profile_dir(home.home(), &profile)
        .is_ok_and(|directory| directory == home.profile_dir())
}

/// Bind retained excerpts to their actual file. A later appended opt-out,
/// replacement or rewrite invalidates the consent even if the global memory
/// settings were untouched. No transcript text is kept by the witness.
fn review_source(store: &TranscriptStore, id: &SessionId) -> Option<MobileLocalReviewSource> {
    let path = store.transcript_path(id).ok()?;
    let file = std::fs::symlink_metadata(path).ok()?;
    if !file.is_file() {
        return None;
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (file.dev(), file.ino(), file.ctime(), file.ctime_nsec())
    };
    #[cfg(not(unix))]
    let identity = file.created().ok();
    let bytes = serde_json::to_vec(&(file.len(), file.modified().ok()?, identity)).ok()?;
    Some(MobileLocalReviewSource {
        session_id: id.as_str().to_owned(),
        snapshot: blake3::hash(&bytes).to_hex().to_string(),
    })
}

/// Called again at model admission. The private room is covered separately
/// by its live lease. The broader run can bind all four pages at once.
pub(crate) fn review_sources_current(
    home: &AppHome,
    uia: &str,
    sources: &[MobileLocalReviewSource],
    broader: bool,
) -> bool {
    if sources.is_empty() {
        return true;
    }
    let limit = if broader {
        MAX_BROAD_SOURCES
    } else {
        MAX_QUICK_SOURCES
    };
    if sources.len() > limit {
        return false;
    }
    let config = home.local_host_config();
    let root = config.sessions_root();
    let records = RecordStore::new(&config.host_state_dir());
    let store = TranscriptStore::new(&root);
    sources.iter().all(|witness| {
        SessionId::try_from_str(&witness.session_id).is_ok_and(|session| {
            eligible(home, uia, &root, &records, &store, &session)
                && review_source(&store, &session).as_ref() == Some(witness)
        })
    })
}

fn ordinary_row(row: &SessionRow) -> bool {
    row.purpose == SessionRowPurpose::Unknown
        && row.project_key.as_deref().is_none_or(str::is_empty)
        && row
            .memory
            .as_ref()
            .is_none_or(|memory| memory.state == ProjectMemoryState::Ordinary)
}

fn eligible(
    home: &AppHome,
    uia_id: &str,
    root: &Path,
    records: &RecordStore,
    store: &TranscriptStore,
    id: &SessionId,
) -> bool {
    matches!(
        crate::uia::chat_can_teach_uia(home, id.as_str(), uia_id),
        Ok(true)
    ) && owner_record(records, id)
        && matches!(session_part(root, id), Ok(None))
        && meta::load(root, id).is_ok_and(|meta| {
            meta.is_none_or(|meta| {
                meta.session_id == *id
                    && meta.version == harw_session_store::SESSION_META_VERSION
                    && meta.project_key.as_deref().is_none_or(str::is_empty)
            })
        })
        && matches!(store.catalog_session_purpose(id), Ok(None))
}

fn owner_record(records: &RecordStore, id: &SessionId) -> bool {
    // A profile-only transcript may have been imported. Its sidecar does
    // not identify an owner; require the embedded host's durable record.
    records.load(id).is_ok_and(|record| {
        record.is_some_and(|record| {
            record.session_id == *id
                && record.owner_principal == crate::home::PHONE_OWNER_ID
                && record.fresh_human_origin
                && record.manual_cloud_work_receipt.is_none()
                && record.exact_rewrites.is_empty()
                && record.tenant.is_none()
                && record.owner_agent.is_none()
                && record.tool_agents.is_empty()
        })
    })
}

fn read_chat(
    store: &TranscriptStore,
    source: &DurableTranscripts,
    session: &SessionId,
    mut review: ChatReview,
    current: &dyn Fn() -> bool,
) -> Option<ChatReview> {
    let horizon = head(store, session).ok()?.next_sequence;
    if horizon == 0 {
        return Some(review);
    }

    // Snapshot cost is bounded per JSONL record. Every retained record is
    // visited, including older messages of long archived conversations.
    let mut snapshot = store.snapshot_reader(session, u64::MAX).ok()?;
    let floor = source.canonical_floor(session, horizon).ok()?;
    let hosted_thread = format!("session-host:{session}");
    let mut next = 0;
    for record in snapshot.by_ref() {
        let record = record.ok()?;
        if !current() || record.session_id != *session || record.sequence != next || next >= horizon
        {
            return None;
        }
        next += 1;
        if record.sequence >= floor {
            observe_user_message(&mut review, record, session.as_str(), &hosted_thread)?;
        }
    }
    (next == horizon && store.snapshot_is_current(session, &snapshot).ok()?).then_some(review)
}

fn observe_user_message(
    review: &mut ChatReview,
    mut record: TranscriptRecord,
    session_thread: &str,
    hosted_thread: &str,
) -> Option<()> {
    if record.kind != RecordKind::Item
        || record
            .payload
            .get("type")
            .and_then(serde_json::Value::as_str)
            != Some("user_message")
    {
        return Some(());
    }
    if ![session_thread, hosted_thread].contains(&record.thread.as_str()) {
        return Some(());
    }
    // Read only the visible text parts. The separate file context is never
    // sent to the suggestion pass, and media are never resolved.
    record.payload.as_object_mut()?.remove("type");
    let message: UserMessageItem = serde_json::from_value(record.payload).ok()?;
    let text = message
        .content
        .into_iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text),
            ContentPart::ImageUrl { .. } | ContentPart::Media { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !text.starts_with(harw_session_host::host::session_control::STEER_MARKER) {
        review.observe(&text);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::HostedState;
    use harw_session_host::record::HostedSessionRecord;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn record(
        session: &SessionId,
        thread: &str,
        sequence: u64,
        kind: RecordKind,
        payload: serde_json::Value,
    ) -> TranscriptRecord {
        TranscriptRecord {
            session_id: session.clone(),
            thread: harw_types::ThreadRef::from_str(thread),
            sequence,
            recorded_at: jiff::Timestamp::UNIX_EPOCH,
            kind,
            payload,
        }
    }

    fn message(id: &str, role: &str, text: &str) -> serde_json::Value {
        json!({
            "type": role,
            "id": id,
            "content": [{"type": "text", "text": text}]
        })
    }

    #[test]
    fn cursors_are_scoped_to_the_link_and_the_selected_uia() {
        let cursor = "link-one\nuia-one\np1.abcdef";
        assert!(matches!(
            unbind_cursor("link-one\nuia-one\n", cursor),
            Ok("p1.abcdef")
        ));
        assert!(unbind_cursor("link-one\nuia-two\n", cursor).is_err());
        assert!(unbind_cursor("link-two\nuia-one\n", cursor).is_err());
        let broad_scope = format!("{BROAD_CURSOR_PREFIX}link-one\nuia-one\n");
        let broad_cursor = format!("{broad_scope}p1.abcdef");
        assert!(unbind_cursor(&broad_scope, cursor).is_err());
        assert!(unbind_cursor("link-one\nuia-one\n", &broad_cursor).is_err());
        assert!(matches!(
            unbind_cursor(&broad_scope, &broad_cursor),
            Ok("p1.abcdef")
        ));
    }

    #[test]
    fn only_a_durable_phone_owner_record_can_authorize_a_transcript() -> TestResult {
        let directory = tempfile::tempdir()?;
        let records = RecordStore::new(directory.path());
        let session = SessionId::try_from_str("chat")?;
        assert!(!owner_record(&records, &session));
        let mut record = owner_hosted_record(&session);
        record.fresh_human_origin = false;
        records.save(&record)?;
        // A fork can contain seeded text from a source with No Memory.
        assert!(!owner_record(&records, &session));
        record.fresh_human_origin = true;
        records.save(&record)?;
        assert!(owner_record(&records, &session));
        record.owner_principal = "other-owner".into();
        records.save(&record)?;
        assert!(!owner_record(&records, &session));
        record.owner_principal = crate::home::PHONE_OWNER_ID.into();
        record.owner_agent = Some("agent".into());
        records.save(&record)?;
        assert!(!owner_record(&records, &session));
        record.owner_agent = None;
        record.tenant = Some(harw_types::TenantId::from_str("another-tenant"));
        records.save(&record)?;
        assert!(!owner_record(&records, &session));
        Ok(())
    }

    #[test]
    fn broader_admission_accepts_four_pages_of_current_witnesses() -> TestResult {
        let directory = tempfile::tempdir()?;
        let home = AppHome::open(directory.path())?;
        let config = home.local_host_config();
        let store = TranscriptStore::new(&config.sessions_root());
        let records = RecordStore::new(&config.host_state_dir());
        let session = SessionId::try_from_str("chat")?;
        let uia = crate::home::PHONE_UIA_ID;
        records.save(&owner_hosted_record(&session))?;
        store.append(&notice(&session, 0, "For my projects I use Kotlin."))?;
        let witness = review_source(&store, &session).ok_or("missing source witness")?;
        let many = vec![witness; MAX_BROAD_SOURCES + 1];
        assert!(review_sources_current(
            &home,
            uia,
            &many[..MAX_QUICK_SOURCES],
            false
        ));
        assert!(!review_sources_current(
            &home,
            uia,
            &many[..MAX_QUICK_SOURCES + 1],
            false
        ));
        assert!(review_sources_current(
            &home,
            uia,
            &many[..MAX_BROAD_SOURCES],
            true
        ));
        assert!(!review_sources_current(&home, uia, &many, true));
        store.append(&notice(&session, 1, "Do not save anything from this chat."))?;
        assert!(!review_sources_current(&home, uia, &many[..1], true));
        Ok(())
    }

    fn owner_hosted_record(session: &SessionId) -> HostedSessionRecord {
        HostedSessionRecord {
            session_id: session.clone(),
            tenant: None,
            owner_principal: crate::home::PHONE_OWNER_ID.into(),
            fresh_human_origin: true,
            creator_execution: None,
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace: None,
            title: None,
            created_at: jiff::Timestamp::UNIX_EPOCH,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            state: HostedState::Closed,
            host_epoch: 1,
            generation: 0,
            owner_agent: None,
            tool_agents: Vec::new(),
            agent: None,
        }
    }

    #[test]
    fn reads_current_owner_text_without_superseded_messages_or_other_sources() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::new(directory.path());
        let source = DurableTranscripts::open(directory.path())?;
        let session = SessionId::try_from_str("chat")?;
        let rows = [
            record(
                &session,
                "session-host:chat",
                0,
                RecordKind::Item,
                message("old", "user_message", "I prefer black tea."),
            ),
            record(
                &session,
                "session-host:chat",
                1,
                RecordKind::Lifecycle,
                json!({"marker": "history_replace_started", "item_count": 1}),
            ),
            record(
                &session,
                "session-host:chat",
                2,
                RecordKind::Item,
                json!({
                    "type": "user_message",
                    "id": "current",
                    "content": [
                        {"type": "text", "text": "I prefer jasmine tea."},
                        {"type": "image_url", "url": "https://example.invalid", "detail": null}
                    ],
                    "file_context": "I prefer green tea."
                }),
            ),
            record(
                &session,
                "session-host:chat",
                3,
                RecordKind::Lifecycle,
                json!({"marker": "history_replaced", "item_count": 1}),
            ),
            record(
                &session,
                "session-host:chat",
                4,
                RecordKind::Item,
                message("answer", "assistant_message", "I prefer coffee."),
            ),
            record(
                &session,
                "other-thread",
                5,
                RecordKind::Item,
                message("foreign", "user_message", "I prefer mint tea."),
            ),
            record(
                &session,
                "session-host:chat",
                6,
                RecordKind::Item,
                json!({
                    "type": "user_message",
                    "id": "opt-out",
                    "content": [
                        {"type": "text", "text": "Don't remember this."},
                        {"type": "text", "text": "I prefer oolong tea."}
                    ]
                }),
            ),
            record(
                &session,
                "session-host:chat",
                7,
                RecordKind::Item,
                message(
                    "steer",
                    "user_message",
                    "[harw-assistant] Follow up.\nI prefer lemon tea.",
                ),
            ),
        ];
        store.append_group(&rows)?;
        let review = read_chat(&store, &source, &session, ChatReview::default(), &|| true)
            .ok_or("chat unavailable")?;
        assert_eq!(review.finish(), ["I prefer jasmine tea."]);
        let saved = ["I prefer jasmine tea!".to_owned()];
        let again = read_chat(
            &store,
            &source,
            &session,
            ChatReview::excluding(&saved),
            &|| true,
        )
        .ok_or("chat unavailable")?;
        assert_eq!(again.existing().count(), 1);
        assert!(again.finish().is_empty());
        Ok(())
    }

    #[test]
    fn a_late_opt_out_changes_the_review_source_before_dispatch() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::new(directory.path());
        let session = SessionId::try_from_str("chat")?;
        let append = |sequence, text| {
            store.append(&record(
                &session,
                "chat",
                sequence,
                RecordKind::Item,
                message(&format!("message-{sequence}"), "user_message", text),
            ))
        };
        append(0, "I prefer jasmine tea.")?;
        let source = review_source(&store, &session).ok_or("missing source")?;
        assert!(review_source(&store, &session).as_ref() == Some(&source));
        append(1, "Do not remember anything from this chat.")?;
        assert!(review_source(&store, &session).as_ref() != Some(&source));
        Ok(())
    }

    #[test]
    fn rejects_an_unfinished_history_change_and_a_cancelled_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::new(directory.path());
        let source = DurableTranscripts::open(directory.path())?;
        let session = SessionId::try_from_str("chat")?;
        store.append(&record(
            &session,
            "chat",
            0,
            RecordKind::Item,
            message("first", "user_message", "I prefer jasmine tea."),
        ))?;
        assert!(read_chat(&store, &source, &session, ChatReview::default(), &|| false).is_none());
        store.append(&record(
            &session,
            "chat",
            1,
            RecordKind::Lifecycle,
            json!({"marker": "history_replace_started", "item_count": 1}),
        ))?;
        assert!(read_chat(&store, &source, &session, ChatReview::default(), &|| true).is_none());
        Ok(())
    }

    #[test]
    fn broader_room_bridge_plans_four_pages_and_honors_opt_out() {
        use super::super::{
            broad_memory_page_ends, local_broad_memory_suggestions, local_memory_suggestions,
        };

        let mut messages: Vec<_> = (0..=96)
            .map(|index| format!("For my projects I use editor {index}."))
            .collect();
        assert!(
            local_memory_suggestions(messages.clone(), Vec::new())
                .suggestions
                .is_empty()
        );
        let page = local_broad_memory_suggestions(messages.clone(), Vec::new());
        assert!(page.limited);
        assert_eq!(
            broad_memory_page_ends(page.suggestions),
            Some(vec![24, 48, 72, 96])
        );
        messages.push("Do not save anything from this chat.".into());
        let page = local_broad_memory_suggestions(messages, Vec::new());
        assert!(page.suppressed);
        assert_eq!(broad_memory_page_ends(page.suggestions), Some(Vec::new()));
    }

    #[test]
    fn broader_ordinary_scan_keeps_only_current_owner_material() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::new(directory.path());
        let source = DurableTranscripts::open(directory.path())?;
        let session = SessionId::try_from_str("chat")?;
        let owner = notice(&session, 0, "For my projects I use Kotlin.");
        let reply = record(
            &session,
            "session-host:chat",
            1,
            RecordKind::Item,
            message("reply", "assistant_message", "For my projects I use Go."),
        );
        store.append_group(&[owner, reply])?;
        let read = || {
            read_chat(
                &store,
                &source,
                &session,
                ChatReview::default().broader(),
                &|| true,
            )
            .ok_or("chat unavailable")
        };
        assert_eq!(read()?.finish(), ["For my projects I use Kotlin."]);
        store.append(&notice(&session, 2, "Do not save anything from this chat."))?;
        let removed = read()?;
        assert!(removed.suppressed());
        assert!(removed.finish().is_empty());
        Ok(())
    }

    fn notice(session: &SessionId, sequence: u64, text: &str) -> TranscriptRecord {
        record(
            session,
            "session-host:chat",
            sequence,
            RecordKind::Item,
            message(&format!("message-{sequence}"), "user_message", text),
        )
    }
}
