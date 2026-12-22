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
    pub(crate) name: String,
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
            name: row.name.clone(),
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
