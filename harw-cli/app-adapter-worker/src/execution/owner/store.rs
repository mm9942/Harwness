//! One encrypted row per independently provisioned owner domain. All sharing
//! jobs contend on that row. Never create a book on read, retry or recovery.
use super::*;
use harw_secrets::{CryptoPolicy, SecretId, SecretRecord, envelope};
use rusqlite::params;
use secrecy::ExposeSecret;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ROWS: usize = 128;
const MAX_LIMITS: usize = 512;

impl Ledger<'_> {
    fn partition(&self) -> Result<Digest, Error> {
        let d = self.domain;
        if d.owner == 0 || d.generation == 0 || d.incarnation == [0; 32] {
            return Err(Error::Denied);
        }
        let bytes = serde_json::to_vec(&d).map_err(|_| Error::Invalid)?;
        Ok(blake3::derive_key("harwness.paired.owner.partition.v1", &bytes))
    }

    pub(super) fn load(&self, tx: &Transaction<'_>, expected: Head) -> Result<Book, Error> {
        if tx.is_autocommit() || expected.revision == 0 || expected.digest == [0; 32] {
            return Err(Error::Stale);
        }
        let partition = self.partition()?;
        let raw: Vec<u8> = tx.query_row(
            "SELECT sealed FROM paired_owner_v1 WHERE partition=?1 AND revision=?2
             AND digest=?3 AND length(sealed) BETWEEN 1 AND ?4",
            params![partition.as_slice(), expected.revision, expected.digest.as_slice(),
                MAX_BYTES as i64], |row| row.get(0),
        ).map_err(|_| Error::Stale)?;
        if *blake3::hash(&raw).as_bytes() != expected.digest { return Err(Error::Stale); }
        let sealed: SecretRecord = serde_json::from_slice(&raw).map_err(|_| Error::Stale)?;
        let plain = envelope::open_v3(self.key, &sealed).map_err(|_| Error::Denied)?;
        let book: Book = serde_json::from_slice(plain.expose_secret()).map_err(|_| Error::Stale)?;
        if book.domain != self.domain || book.revision != expected.revision
            || book.balances.len() > MAX_LIMITS || book.rows.len() > MAX_ROWS
        {
            return Err(Error::Stale);
        }
        Ok(book)
    }

    fn save(
        &self, tx: &Transaction<'_>, previous: Option<Head>, mut book: Book,
        current: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Head, Error> {
        let partition = self.partition()?;
        let revision = book.revision.checked_add(1).ok_or(Error::Conflict)?;
        if revision > i64::MAX as u64 { return Err(Error::Conflict); }
        book.revision = revision;
        let plain = Zeroizing::new(serde_json::to_vec(&book).map_err(|_| Error::Invalid)?);
        let sealed = envelope::seal_v3(self.key, &CryptoPolicy::strongest(),
            SecretId::new(), &plain).map_err(|_| Error::Denied)?;
        let bytes = serde_json::to_vec(&sealed).map_err(|_| Error::Invalid)?;
        if bytes.len() > MAX_BYTES { return Err(Error::Busy); }
        let digest = *blake3::hash(&bytes).as_bytes();
        current()?;
        if tx.is_autocommit() { return Err(Error::Stale); }
        let n = match previous {
            None => tx.execute(
                "INSERT INTO paired_owner_v1(partition, revision, digest, sealed)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(partition) DO NOTHING",
                params![partition.as_slice(), revision, digest.as_slice(), bytes],
            ),
            Some(head) => tx.execute(
                "UPDATE paired_owner_v1 SET revision=?2, digest=?3, sealed=?4
                 WHERE partition=?1 AND revision=?5 AND digest=?6",
                params![partition.as_slice(), revision, digest.as_slice(), bytes,
                    head.revision, head.digest.as_slice()],
            ),
        }.map_err(|_| Error::Unknown)?;
        if n != 1 { return Err(Error::Conflict); }
        Ok(Head { revision, digest })
    }

    /// Enrollment only. The guard must establish a brand new owner incarnation
    /// and independently authorized limits. Never call on a missing checkpoint.
    pub fn provision(
        &self, tx: &Transaction<'_>, limits: Vec<Limit>,
        fresh: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Head, Error> {
        self.partition()?;
        if tx.is_autocommit() || limits.len() < 5 || limits.len() > MAX_LIMITS {
            return Err(Error::Denied);
        }
        for (i, limit) in limits.iter().enumerate() {
            if limit.admissions == 0 || limit.tokens == 0
                || limits[..i].iter().any(|b| b.bucket == limit.bucket)
            {
                return Err(Error::Denied);
            }
        }
        tx.execute_batch("CREATE TABLE IF NOT EXISTS paired_owner_v1(
            partition BLOB PRIMARY KEY NOT NULL CHECK(length(partition)=32),
            revision INTEGER NOT NULL CHECK(revision>0),
            digest BLOB NOT NULL CHECK(length(digest)=32),
            sealed BLOB NOT NULL CHECK(length(sealed) BETWEEN 1 AND 8388608)
        ) WITHOUT ROWID").map_err(|_| Error::Unknown)?;
        let book = Book { domain: self.domain, revision: 0, balances: limits, rows: Vec::new() };
        self.save(tx, None, book, fresh)
    }

    /// Register an existing authorized claim exactly once. A missing intent
    /// is never interpreted as Available by readback or compare_exchange.
    pub fn assign(
        &self, tx: &Transaction<'_>, expected: Head, a: &Assignment<'_>,
        current: impl FnOnce() -> Result<u64, Error>,
    ) -> Result<Head, Error> {
        let mut book = self.load(tx, expected)?;
        let r = &a.stage.admission.request;
        if book.rows.len() >= MAX_ROWS { return Err(Error::Busy); }
        let job = a.job_key();
        if book.rows.iter().any(|row| row.job == job || row.operation == r.operation_id
            || row.reservation == r.budget_reservation.id)
        {
            return Err(Error::Conflict);
        }
        if a.buckets().iter().any(|key| !book.balances.iter().any(|b| &b.bucket == key)) {
            return Err(Error::Denied);
        }
        let assignment = a.pin(self.domain)?;
        let revision = book.revision.checked_add(1).ok_or(Error::Conflict)?;
        book.rows.push(Row {
            revision,
            job, operation: r.operation_id, reservation: r.budget_reservation.id,
            assignment, state: Status::Available,
        });
        self.save(tx, Some(expected), book, || {
            a.stage.check_translation(current()?).map_err(|_| Error::Revoked)
        })
    }

    /// The owner holds authenticated caller, grant, assignment and authority
    /// guards through commit. Recheck them inside current without taking job
    /// or mirror locks. The returned checkpoint is provisional until commit.
    /// Supply the last observed Snapshot revision for this assignment.
    /// On success the new assignment revision equals the returned Head revision.
    pub fn compare_exchange(
        &self, tx: &Transaction<'_>, expected: Head, a: &Assignment<'_>,
        prior: u64, change: Change<'_>,
        current: impl FnOnce() -> Result<u64, Error>,
    ) -> Result<Head, Error> {
        let mut book = self.load(tx, expected)?;
        book.transition(a, prior, change)?;
        self.save(tx, Some(expected), book, || {
            a.stage.check_translation(current()?).map_err(|_| Error::Revoked)
        })
    }

    /// Hold the owner guard throughout. Read the independent checkpoint on
    /// each callback, never the writer's tentative Head or a cached copy.
    /// Both checkpoint reads run outside the short SQLite read transaction.
    pub fn readback(
        &self, db: &mut rusqlite::Connection, a: &Assignment<'_>,
        mut checkpoint: impl FnMut(Domain) -> Result<Head, Error>,
        current: impl FnOnce() -> Result<u64, Error>,
    ) -> Result<Snapshot, Error> {
        if !db.is_autocommit() { return Err(Error::Stale); }
        let expected = checkpoint(self.domain)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
            .map_err(|_| Error::Unknown)?;
        let dirty: i64 = tx.query_row("PRAGMA read_uncommitted", [], |row| row.get(0))
            .map_err(|_| Error::Stale)?;
        if dirty != 0 { return Err(Error::Stale); }
        let book = self.load(&tx, expected)?;
        tx.commit().map_err(|_| Error::Unknown)?;
        if checkpoint(self.domain)? != expected { return Err(Error::Stale); }
        let row = &book.rows[book.position(a)?];
        a.stage.check_translation(current()?).map_err(|_| Error::Revoked)?;
        if row.revision == 0 || row.revision > book.revision { return Err(Error::Stale); }
        let allocation = match &row.state {
            Status::Available => Allocation::Available,
            Status::Reserved => Allocation::Reserved,
            Status::Unknown => Allocation::Unknown,
            Status::Settled(batch) => Allocation::Settled(Box::new(batch.open(a.stage)?)),
        };
        Ok(Snapshot { head: expected, revision: row.revision, allocation })
    }

    /// Supply run_managed with an actual settled row. Keep the authoritative
    /// checkpoint guard separate from this short read transaction.
    pub fn reopen(
        &self, db: &mut rusqlite::Connection, a: &Assignment<'_>,
        checkpoint: impl FnMut(Domain) -> Result<Head, Error>,
        current: impl FnOnce() -> Result<u64, Error>,
    ) -> Result<Reopened, Error> {
        let snapshot = self.readback(db, a, checkpoint, current)?;
        let Allocation::Settled(row) = snapshot.allocation else {
            return Err(Error::Stale);
        };
        Ok(Reopened {
            domain: self.domain, head: snapshot.head, claim: a.claim.clone(),
            stage: a.stage.review_commitment().map_err(|_| Error::Stale)?,
            binding: a.binding, recipient: a.recipient, row,
        })
    }
}
