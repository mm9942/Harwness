//! Durable owner transitions. SQL commit and the independent checkpoint
//! are separate writes. Never treat this proof as permission to invoke.
use super::*;
pub use rusqlite::Connection as OwnerConnection;

pub enum Write<'a> {
    Assign,
    Change { allocation_revision: u64, change: Change<'a> },
}

/// Only a committed and re-read owner book produces this value. The native
/// owner must advance the independent checkpoint before acknowledging it.
#[must_use]
pub struct CommittedAdvance {
    domain: Domain,
    before: Head,
    after: Head,
}

impl CommittedAdvance {
    pub fn successor(self, domain: Domain, expected: Head) -> Result<Head, Error> {
        if self.domain != domain || self.before != expected
            || expected.revision.checked_add(1) != Some(self.after.revision)
            || self.after.digest == [0; 32] || self.after.digest == expected.digest
        {
            return Err(Error::Stale);
        }
        Ok(self.after)
    }
}

impl Ledger<'_> {
    /// Caller holds the independent writer guard as well as the exact live
    /// owner authorization. The current callback must not reenter either
    /// store. It checks the grant, assignment and owner clock, not a client.
    pub fn commit(
        &self, db: &mut OwnerConnection, expected: Head, assignment: &Assignment<'_>,
        write: Write<'_>, mut current: impl FnMut() -> Result<u64, Error>,
    ) -> Result<CommittedAdvance, Error> {
        if !db.is_autocommit() { return Err(Error::Stale); }
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| Error::Busy)?;
        let dirty: i64 = tx.query_row("PRAGMA read_uncommitted", [], |r| r.get(0))
            .map_err(|_| Error::Invalid)?;
        let sync: i64 = tx.query_row("PRAGMA main.synchronous", [], |r| r.get(0))
            .map_err(|_| Error::Invalid)?;
        let mode: String = tx.query_row("PRAGMA main.journal_mode", [], |r| r.get(0))
            .map_err(|_| Error::Invalid)?;
        if dirty != 0 || sync < 2 || !matches!(mode.as_str(), "delete" | "truncate" | "persist" | "wal") {
            return Err(Error::Denied);
        }
        let mut last = current()?;
        let mut fresh = || {
            let now = current()?;
            if !assignment.stage.owner_window(last).contains(&now) {
                return Err(Error::Revoked);
            }
            last = now;
            Ok(now)
        };
        let next = match write {
            Write::Assign => self.assign(&tx, expected, assignment, &mut fresh)?,
            Write::Change { allocation_revision, change } => self.compare_exchange(
                &tx, expected, assignment, allocation_revision, change, &mut fresh,
            )?,
        };
        fresh()?;
        tx.commit().map_err(|_| Error::Unknown)?;
        // An ambiguous commit, lost readback or changed decision fences
        // the writer. Never infer rollback or retry a reservation here.
        let read = db.transaction().map_err(|_| Error::Unknown)?;
        let book = self.load(&read, next).map_err(|_| Error::Unknown)?;
        let i = book.position(assignment).map_err(|_| Error::Unknown)?;
        if book.rows[i].revision != next.revision { return Err(Error::Unknown); }
        read.commit().map_err(|_| Error::Unknown)?;
        fresh().map_err(|_| Error::Unknown)?;
        Ok(CommittedAdvance { domain: self.domain, before: expected, after: next })
    }
}
