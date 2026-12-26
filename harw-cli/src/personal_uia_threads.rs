//! The additional named conversations of one personal instance. A sealed file
//! of the instance holds their names, order and state. Messages and sessions
//! are not here: a session follows from the thread ID, and the host proves its
//! ownership. The canonical conversation is never in the file.

mod remote;
mod storage;
#[cfg(test)]
mod tests;

use std::fs::File;

use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaRecord, ThreadKey},
};
use harw_types::{SessionId, ThreadId};

pub(crate) use remote::{Served, install};

fn unavailable() -> HostError {
    HostError::Denied("Die Gesprächsliste ist nicht verfügbar.".into())
}

/// A listed conversation of this instance.
pub(crate) struct Found {
    pub(crate) archived: bool,
}

/// None is a thread that this instance does not have.
pub(crate) fn find(
    dir: &File,
    key: &AssistantInstanceKey,
    thread: &ThreadId,
) -> Result<Option<Found>, HostError> {
    Ok(storage::read(dir, key)?
        .row(thread.as_str())
        .map(|row| Found {
            archived: row.archived,
        }))
}

/// The open conversations with their names, the newest first.
pub(crate) fn open_rows(
    dir: &File,
    key: &AssistantInstanceKey,
) -> Result<Vec<(ThreadId, String)>, HostError> {
    Ok(storage::read(dir, key)?
        .rows
        .into_iter()
        .rev()
        .filter(|row| !row.archived)
        .map(|row| (ThreadId::from_str(row.id.as_str()), row.name))
        .collect())
}

/// Every registered conversation, including archived conversations.
pub(crate) fn all_ids(dir: &File, key: &AssistantInstanceKey) -> Result<Vec<ThreadId>, HostError> {
    Ok(storage::read(dir, key)?
        .rows
        .into_iter()
        .map(|row| ThreadId::from_str(row.id.as_str()))
        .collect())
}

/// The sessions of all conversations, also of archived ones. The files of a
/// session may not exist yet.
pub(crate) fn sessions(
    dir: &File,
    record: &PersonalUiaRecord,
) -> Result<Vec<SessionId>, HostError> {
    storage::read(dir, &record.instance)?
        .rows
        .iter()
        .map(|row| {
            ThreadKey::of(record, &ThreadId::from_str(row.id.as_str())).map(ThreadKey::session)
        })
        .collect()
}

/// Store a list with these names and archive states.
#[cfg(test)]
pub(crate) fn store_test_threads(
    dir: &File,
    key: &AssistantInstanceKey,
    rows: &[(&str, bool)],
) -> Result<Vec<ThreadId>, HostError> {
    let mut threads = storage::Threads::default();
    for (name, archived) in rows {
        let id = storage::new_id()?;
        let digest = harw_types::ContentDigest::of(id.as_str().as_bytes());
        let mark = storage::Mark {
            id: digest,
            content: digest,
            thread: id.clone(),
        };
        let row = storage::Row {
            id,
            name: (*name).to_owned(),
            revision: 1,
            archived: *archived,
            created_at: jiff::Timestamp::now(),
        };
        threads = threads.commit(row, mark)?;
    }
    // An empty list is never stored.
    if !threads.rows.is_empty() {
        storage::Writer::begin(dir, key)?.save(&threads, || true)?;
    }
    Ok(threads
        .rows
        .iter()
        .map(|row| ThreadId::from_str(row.id.as_str()))
        .collect())
}
