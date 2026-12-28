//! Independent owner-local reconciliation against the actual durable transcript.
//! No raw payload is retained or exported; archived placement/effects are not
//! inferred from a live result. Run this bounded I/O on the owner worker.
use super::*;
use crate::state_store::{StateStore, TranscriptStateStore};
use harw_session_store::{RecordKind, TranscriptStore};
use harw_types::{ItemId, ThreadRef};
use std::path::PathBuf;

const MAX_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARCHIVE_RECORDS: u64 = 32_768;

#[derive(PartialEq, Eq)]
pub(super) struct ArchiveCursor {
    root: PathBuf,
    thread: ThreadRef,
    next: u64,
}
impl ArchiveCursor {
    pub(super) fn capture(store: &dyn StateStore, session: &SessionId) -> Option<Self> {
        let next = store.committed_fork_head(session).ok()??;
        let (root, thread) = store.archive_journal_binding(session)?;
        (next > 0).then_some(Self { root, thread, next })
    }
    fn same_archive(&self, other: &Self) -> bool {
        self.root == other.root && self.thread == other.thread
    }
}
pub(super) struct UserAnchor {
    pub(super) item: ItemId,
    pub(super) cursor: ArchiveCursor,
}

/// Proof of a matching committed, synced transcript window at the instant of
/// verification. Not serializable, not a grant, not proof of actual placement,
/// external effects, source rights or a durable export. Reconcile again at review.
pub struct DurableCaptureSource {
    first: u64,
    end: u64,
}
impl DurableCaptureSource {
    pub(super) fn committed_end(&self) -> u64 {
        self.end
    }

    pub fn record_count(&self) -> u64 {
        self.end - self.first
    }
}
impl ConsentLedger {
    /// A concrete durable StateStore is required, not the in-memory history or
    /// a caller-constructed vector. Incomplete/failed turns are not attested by
    /// this successful-turn path; the independent owner may review them later.
    pub fn reconcile_closed(
        &self,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        store: &TranscriptStateStore,
    ) -> Result<DurableCaptureSource, MountError> {
        let rows = self
            .closed_shapes(binding, closed)
            .ok_or(MountError::Invalid)?;
        let user = closed.user_source.as_ref().ok_or(MountError::Invalid)?;
        let end = closed.source_end.as_ref().ok_or(MountError::Invalid)?;
        let current = ArchiveCursor::capture(store, &binding.session).ok_or(MountError::Invalid)?;
        let first = user.cursor.next.checked_sub(1).ok_or(MountError::Invalid)?;
        if !current.same_archive(&user.cursor)
            || !current.same_archive(end)
            || end.next <= first
            || current.next < end.next
            || current.next > MAX_ARCHIVE_RECORDS
            || !matches!(
                rows.last(),
                Some(Shape::Terminal {
                    state: Terminal::Completed,
                    ..
                })
            )
        {
            return Err(MountError::Invalid);
        }
        let classes = &self
            .entries
            .get(&binding.session)
            .ok_or(MountError::Invalid)?
            .classes;
        let mut requested = HashMap::<ToolCallId, ToolClass>::new();
        let mut completed = HashMap::<ToolCallId, bool>::new();
        for row in rows {
            match row {
                Shape::Requested { call, class, .. } => {
                    requested.insert(call.clone(), *class);
                }
                Shape::Completed { call, success, .. } => {
                    completed.insert(call.clone(), *success);
                }
                _ => {}
            }
        }
        // Observe exact durable items in the original sequence window. The
        // archive reader parses records but we never copy content, tool args,
        // result values, reasoning blocks, attachments, or raw provider data.
        let archive = TranscriptStore::new(&current.root);
        let mut reader = archive
            .snapshot_reader(&binding.session, MAX_ARCHIVE_BYTES)
            .map_err(|_| MountError::Invalid)?;
        let mut seq = 0u64;
        let mut users = 0;
        let mut assistants = 0usize;
        let mut seen_calls = HashSet::new();
        let mut seen_results = HashSet::new();
        for record in reader.by_ref() {
            let record = record.map_err(|_| MountError::Invalid)?;
            if record.sequence != seq
                || record.session_id != binding.session
                || record.thread != current.thread
                || seq >= MAX_ARCHIVE_RECORDS
            {
                return Err(MountError::Invalid);
            }
            seq += 1;
            if record.sequence < first || record.sequence >= end.next {
                continue;
            }
            if record.kind != RecordKind::Item {
                if record.sequence == first {
                    return Err(MountError::Invalid);
                }
                continue;
            }
            let payload = &record.payload;
            let kind = payload
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or(MountError::Invalid)?;
            let id = || {
                payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or(MountError::Invalid)
            };
            let call = || {
                payload
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .and_then(|id| ToolCallId::try_from_str(id).ok())
                    .ok_or(MountError::Invalid)
            };
            if record.sequence == first && kind != "user_message" {
                return Err(MountError::Invalid);
            }
            match kind {
                "user_message" => {
                    if users != 0 || record.sequence != first || id()? != user.item.as_str() {
                        return Err(MountError::Invalid);
                    }
                    users += 1;
                }
                "assistant_message" => {
                    if closed
                        .assistant_ids
                        .get(assistants)
                        .and_then(|item| item.as_ref())
                        .map(ItemId::as_str)
                        != Some(id()?)
                    {
                        return Err(MountError::Invalid);
                    }
                    assistants += 1;
                }
                "tool_call" => {
                    let call = call()?;
                    let name = payload
                        .get("tool_name")
                        .and_then(|v| v.as_str())
                        .ok_or(MountError::Invalid)?;
                    if requested.get(&call).is_none()
                        || closed.tool_names.get(&call).map(String::as_str) != Some(name)
                        || requested.get(&call) != classes.get(name)
                        || !seen_calls.insert(call)
                    {
                        return Err(MountError::Invalid);
                    }
                }
                "tool_result" => {
                    let call = call()?;
                    let success = match payload
                        .get("result")
                        .and_then(|v| v.get("status"))
                        .and_then(|v| v.as_str())
                    {
                        Some("success") => true,
                        Some("error") => false,
                        _ => return Err(MountError::Invalid),
                    };
                    if !seen_calls.contains(&call)
                        || completed.get(&call) != Some(&success)
                        || !seen_results.insert(call)
                    {
                        return Err(MountError::Invalid);
                    }
                }
                "reasoning" | "background_result" | "error" => {}
                _ => return Err(MountError::Invalid),
            }
        }
        if seq != current.next
            || users != 1
            || assistants != closed.assistant_ids.len()
            || assistants
                != rows
                    .iter()
                    .filter(|row| matches!(row, Shape::AssistantMessage { .. }))
                    .count()
            || closed.tool_names.len() != requested.len()
            || seen_calls.len() != requested.len()
            || seen_results.len() != completed.len()
            || !archive
                .confirm_snapshot_durable(&binding.session, &reader)
                .map_err(|_| MountError::Invalid)?
            || ArchiveCursor::capture(store, &binding.session).as_ref() != Some(&current)
            || self.closed_shapes(binding, closed).is_none()
        {
            return Err(MountError::Invalid);
        }
        Ok(DurableCaptureSource {
            first,
            end: end.next,
        })
    }
}
