//! Job ledgers of projects with their own memory, as the overview reads them.
//!
//! A job of such a project is listed as `<ledger>:<work id>`. A stored id never
//! contains `:`, so the id alone leads to exactly one ledger and equal ids of
//! two ledgers stay apart in every client.

use std::sync::Arc;

use harw_session_store::JobStore;
use harw_types::{ContentDigest, WorkId};

#[cfg(test)]
mod tests;

/// Length of a [`LedgerId`]. With the full part id a listed job id would exceed
/// the 128 bytes a phone accepts.
const LEDGER_CHARS: usize = 32;

/// Names one project ledger towards clients: stable across restarts, and it does
/// not show the part's directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LedgerId(String);

impl LedgerId {
    /// The ledger of the project part `part`.
    #[must_use]
    pub fn of_part(part: &str) -> Self {
        let source = [b"harw.job-ledger/v1\0".as_slice(), part.as_bytes()].concat();
        let mut id = ContentDigest::of(&source).to_string();
        id.truncate(LEDGER_CHARS);
        Self(id)
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// What a ledger id leads to right now.
#[derive(Clone)]
pub enum ProjectLedger {
    Open(Arc<JobStore>),
    /// The project has no jobs: no ledger yet, or it was deleted.
    Empty,
    /// Locked, being deleted or not readable. Never a reason to read another
    /// ledger.
    Unread,
    /// No such project here.
    Unknown,
}

/// The readable project ledgers.
#[derive(Clone, Default)]
pub struct ProjectLedgerList {
    pub open: Vec<(LedgerId, Arc<JobStore>)>,
    /// Work of at least one project could not be read.
    pub unread: bool,
}

/// Ledgers of the active parts. Blocking; creates nothing. The defaults know no
/// parts.
///
/// A job decision calls this under the host's decision lock, so an
/// implementation must not wait for a change of a project.
pub trait ProjectJobLedgers: Send + Sync {
    fn list(&self) -> ProjectLedgerList {
        ProjectLedgerList::default()
    }

    /// Checks only the project of `id`.
    fn open(&self, _id: &LedgerId) -> ProjectLedger {
        ProjectLedger::Unknown
    }
}

/// Which ledgers an admitted caller may use. The host decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobLedgers {
    /// The profile's own ledger only.
    Profile,
    /// Also those of its projects with their own memory.
    WithProjects,
}

/// An answer, and whether it lacks work of a project.
#[derive(Clone, Debug)]
pub struct JobsSeen<T> {
    pub answer: T,
    /// `None`: the answer says nothing about projects with their own memory.
    pub projects_unread: Option<bool>,
}

/// The id clients see. A job of the profile keeps its own.
pub(super) fn wire_id(ledger: Option<&LedgerId>, id: &WorkId) -> WorkId {
    match ledger {
        Some(ledger) => WorkId::from_str(format!("{}:{id}", ledger.as_str())),
        None => id.clone(),
    }
}

/// Ledger and stored id of a listed project job; `None` for every other id.
pub(super) fn split(work_id: &str) -> Option<(LedgerId, &str)> {
    let (ledger, id) = work_id.split_once(':')?;
    let is_ledger = ledger.len() == LEDGER_CHARS
        && ledger
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    let is_stored = !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    (is_ledger && is_stored).then(|| (LedgerId(ledger.to_owned()), id))
}
