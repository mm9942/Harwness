//! Host-only, bounded translation decisions. No agent registry or plaintext persistence.
//! The caller authenticates the grant, source bytes and current clock on every operation.
//! Partition by Scope, keep Head in trusted storage and use a distinct wrapper per scope.
//! Never deserialize authorization from a model. Do not reuse a deleted incarnation.
#![forbid(unsafe_code)]

pub mod review;

use harw_app_adapter::private_job::{Digest, Evidence, Frontier, JobPlan, JobRef, PieceRef, Purpose};
use harw_secrets::{CryptoPolicy, DekWrapper, SecretId, SecretRecord, envelope};
use secrecy::{ExposeSecret, SecretVec};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub enum Error { Denied, Invalid, Stale, Conflict, Limit, Custody }
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub owner: u64,
    pub device: u64,
    pub profile: u64,
    pub series: Option<u64>,
    pub work: u64,
    pub edition: u64,
    pub source_revision: u64,
    pub incarnation: u64,
    pub source_locale: String,
    pub target_locale: String,
}

impl Scope {
    /// Validate the complete private scope before admitting translation or memory access.
    #[must_use]
    pub fn valid(&self) -> bool {
        let locale = |s: &str| s.len() <= 35 && s.split('-').all(|part| {
            !part.is_empty() && part.len() <= 8 && part.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        ![self.owner,self.device,self.profile,self.work,self.edition,
          self.source_revision,self.incarnation].contains(&0)
            && self.series != Some(0) && locale(&self.source_locale)
            && locale(&self.target_locale)
    }

    fn contains(&self, piece: &PieceRef) -> bool {
        piece.source_revision == self.source_revision && piece.edition_or_work == self.edition
    }
}

/// Authenticated native projection. An explicit link covers ONE earlier source
/// occurrence and one target. Host must verify canonical series order and alignment.
pub struct Link {
    pub source: Scope,
    pub target: Scope,
    pub witness: PieceRef,
    pub approved_revision: u64,
    pub destination: PieceRef,
    pub graph_revision: u64,
    pub approved_prior: bool,
    pub source_opted_in: bool,
    pub expires_at: u64,
    pub operation: JobRef,
    pub confirmed_read: bool,
}

/// Permission narrows access to one subject and sense extracted for this stage.
pub struct Grant<'a> {
    pub plan: &'a JobPlan,
    pub job: JobRef,
    pub evidence: Evidence,
    pub scope: &'a Scope,
    pub opted_in: bool,
    pub subject: u64,
    pub sense: u64,
    pub target: PieceRef,
    pub graph_revision: u64,
    pub expires_at: u64,
}

/// No prose payload. All entity, event and sense IDs are host-scoped.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fact {
    Term { surface: String, rendering: String },
    Alias { name: String },
    AgeAtEvent { years: u8, event: u64 },
    Relation { kind: Relation, other: u64, event: u64 },
    AtLocation { place: u64, event: u64 },
    Event { event: u64, follows: Option<u64> },
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Relation { ParentOf, AdoptiveParentOf, BiologicalSibling, AdoptiveSibling,
                    Spouse, Address, Uncertain, DependsOn }

fn label(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.trim() == s && !s.chars().any(char::is_control)
}

impl Fact {
    fn valid(&self, subject: u64) -> bool {
        match self {
            Self::Term { surface, rendering } => label(surface) && label(rendering),
            Self::Alias { name } => label(name),
            Self::AgeAtEvent { event, .. } => *event != 0,
            Self::Relation { other, event, .. } => *other != 0 && *other != subject && *event != 0,
            Self::AtLocation { place, event } => *place != 0 && *event != 0,
            Self::Event { event, follows } =>
                *event != 0 && *follows != Some(0) && *follows != Some(*event),
        }
    }
}

/// One immutable occurrence. No raw book text in provenance.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    chapter: u64, paragraph: u64, range: (u32,u32), span: (u32,u32),
    group: Digest, hash: Digest, chunker: u16, quote_hash: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewed: Option<review::Provenance>,
}
impl Witness {
    fn piece(&self, s: &Scope) -> PieceRef {
        PieceRef { source_revision: s.source_revision, edition_or_work: s.edition,
            chapter_or_spine_occurrence: self.chapter, paragraph: self.paragraph,
            utf8_range: self.range, protected_group_digest: self.group,
            source_hash: self.hash, chunker_version: self.chunker }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    subject: u64, sense: u64, fact: Fact, witness: Witness, locked: bool,
    revision: u64, expires_at: u64, graph_revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book { version: u8, scope: Scope, revision: u64, rows: Vec<Row> }

/// A revision and sealed digest must be pinned outside the untrusted blob.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Head { pub revision: u64, pub digest: Digest }
impl Head {
    pub const EMPTY: Self = Self { revision: 0, digest: [0;32] };
}

/// CAS must atomically compare the authenticated head and replace both values.
/// None permanently tombstones this incarnation. The owner then destroys its key.
pub trait Custody {
    fn load(&self, scope: &Scope) -> Result<(Head, Option<Vec<u8>>)>;
    fn replace(&mut self, scope: &Scope, expected: Head, next: Head,
               encrypted: Option<Vec<u8>>) -> Result<()>;
}

pub struct Decision {
    pub subject: u64, pub sense: u64, pub fact: Fact, pub piece: PieceRef,
    /// Absolute UTF-8 range in the unmodified source run.
    pub span: (u32,u32), pub expires_at: u64, pub locked: bool,
}
pub enum Review { Confirm, UserCorrection }
pub struct Hint {
    pub fact: Fact, pub revision: u64, pub locked: bool, pub evidence: PieceRef,
    pub span: (u32,u32), pub quote_hash: Digest,
}

pub struct Memory<'a, S> {
    store: &'a mut S,
    wrapper: &'a dyn DekWrapper,
    scope: Scope,
}

impl Grant<'_> {
    fn check(&self, scope: &Scope, now: u64, piece: PieceRef) -> Result<()> {
        if self.subject == 0 || self.sense == 0 || !self.plan.retention.curated
            || piece != self.target || !self.opted_in || self.scope != scope || self.job.owner != scope.owner
            || !scope.contains(&piece) || now >= self.expires_at
            || self.graph_revision != self.plan.graph_revision
            || !self.plan.ordered_piece_refs.contains(&piece)
        { return Err(Error::Denied); }
        self.plan.admit(self.job, now, self.evidence).map_err(|_| Error::Denied)
    }
}

impl<'a, S: Custody> Memory<'a, S> {
    pub fn new(store: &'a mut S, wrapper: &'a dyn DekWrapper, scope: Scope) -> Result<Self> {
        if !scope.valid() { return Err(Error::Invalid); }
        Ok(Self { store, wrapper, scope })
    }

    fn read(&self, expected: Head) -> Result<Book> {
        let (head, sealed) = self.store.load(&self.scope)?;
        if head != expected { return Err(Error::Conflict); }
        let Some(bytes) = sealed else {
            if head != Head::EMPTY { return Err(Error::Stale); }
            return Ok(Book { version: 1, scope: self.scope.clone(), revision: 0, rows: vec![] });
        };
        if bytes.len() > 16_777_216 || Digest::from(Sha256::digest(&bytes)) != head.digest {
            return Err(Error::Custody);
        }
        let record: SecretRecord = serde_json::from_slice(&bytes).map_err(|_| Error::Custody)?;
        let plain = envelope::open_v3(self.wrapper, &record).map_err(|_| Error::Custody)?;
        let book: Book = serde_json::from_slice(plain.expose_secret()).map_err(|_| Error::Custody)?;
        if book.version != 1 || book.scope != self.scope || book.revision != head.revision
            || book.rows.len() > 1024 { return Err(Error::Stale); }
        Ok(book)
    }

    fn write(&mut self, expected: Head, mut book: Book) -> Result<Head> {
        book.revision = expected.revision.checked_add(1).ok_or(Error::Limit)?;
        let plain = SecretVec::new(serde_json::to_vec(&book).map_err(|_| Error::Custody)?);
        let sealed = envelope::seal_v3(self.wrapper, &CryptoPolicy::strongest(),
            SecretId::new(), plain.expose_secret()).map_err(|_| Error::Custody)?;
        let bytes = serde_json::to_vec(&sealed).map_err(|_| Error::Custody)?;
        if bytes.len() > 16_777_216 { return Err(Error::Limit); }
        let next = Head { revision: book.revision, digest: Sha256::digest(&bytes).into() };
        self.store.replace(&self.scope, expected, next, Some(bytes))?;
        Ok(next)
    }

    /// Native review only. One sense identifies one assertion history.
    pub fn confirm(&mut self, grant: &Grant<'_>, expected: Head, now: u64,
                   review: Review, decision: Decision, original_run: &str) -> Result<Head> {
        let row = self.prepare(grant, expected, now, &review, decision, original_run, None)?;
        let mut book = self.read(expected)?;
        if !book.append(row, review)? { return Ok(expected); }
        self.write(expected, book)
    }

    fn prepare(&self, grant: &Grant<'_>, expected: Head, now: u64,
               review: &Review, d: Decision, original_run: &str,
               reviewed: Option<review::Provenance>) -> Result<Row> {
        grant.check(&self.scope, now, d.piece)?;
        if grant.subject != d.subject || grant.sense != d.sense || d.expires_at <= now
            || d.expires_at > grant.expires_at
            || d.subject == 0 || d.sense == 0 || !d.fact.valid(d.subject)
            || (d.locked && !matches!(review, Review::UserCorrection))
        { return Err(Error::Denied); }
        let p = d.piece;
        let (start,end) = p.utf8_range;
        let (a,b) = d.span;
        if original_run.len() > 2_097_152 || a < start || b > end || a >= b {
            return Err(Error::Invalid);
        }
        let source = original_run.get(start as usize..end as usize).ok_or(Error::Invalid)?;
        let quote = original_run.get(a as usize..b as usize).ok_or(Error::Invalid)?;
        if Digest::from(Sha256::digest(source.as_bytes())) != p.source_hash
            || quote.trim().is_empty() || quote.len() > 512 { return Err(Error::Invalid); }
        match &d.fact {
            Fact::Term { surface, .. } if surface != quote => return Err(Error::Invalid),
            Fact::Alias { name } if name != quote => return Err(Error::Invalid),
            _ => {}
        }
        let witness = Witness { chapter: p.chapter_or_spine_occurrence, paragraph: p.paragraph,
            range: p.utf8_range, span: d.span, group: p.protected_group_digest,
            hash: p.source_hash, chunker: p.chunker_version,
            quote_hash: Sha256::digest(quote.as_bytes()).into(), reviewed };
        Ok(Row { subject: d.subject, sense: d.sense, fact: d.fact, witness,
            locked: d.locked, revision: expected.revision.checked_add(1).ok_or(Error::Limit)?,
            expires_at: d.expires_at, graph_revision: grant.graph_revision })
    }

    /// Retrieve a single authorized sense. No enumeration or free-text search.
    /// A cross-edition request needs a host-approved, revision-specific alignment.
    pub fn lookup(&self, grant: &Grant<'_>, expected: Head, now: u64,
                  target: PieceRef, subject: u64, sense: u64, frontier: Frontier,
                  link: Option<&Link>) -> Result<Option<Hint>> {
        self.lookup_inner(grant, expected, now, target, subject, sense, frontier, link, false)
    }

    fn lookup_inner(&self, grant: &Grant<'_>, expected: Head, now: u64,
                    target: PieceRef, subject: u64, sense: u64, frontier: Frontier,
                    link: Option<&Link>, reviewed_only: bool) -> Result<Option<Hint>> {
        grant.check(grant.scope, now, target)?;
        if grant.subject != subject || grant.sense != sense { return Err(Error::Denied); }
        let s = &self.scope;
        if let Some(l) = link {
            if !l.source_opted_in || now >= l.expires_at || l.operation != grant.job
                || l.source != *s || l.target != *grant.scope || !l.target.valid()
                || s.series.is_none() || s.series != l.target.series
                || s.owner != l.target.owner || s.device != l.target.device
                || s.profile != l.target.profile || s.target_locale != l.target.target_locale
                || s.source_locale != l.target.source_locale || !s.contains(&l.witness)
                || l.destination != target || l.graph_revision != grant.graph_revision
                || !l.confirmed_read || !l.approved_prior || s.edition == l.target.edition
            { return Err(Error::Denied); }
        } else if s != grant.scope { return Err(Error::Denied); }
        let count = grant.plan.ordered_piece_refs.len();
        let frontier = match frontier {
            Frontier::Reader { confirmed } if confirmed <= count => (confirmed, false),
            Frontier::Job { validated, granted: true } if validated <= count => (validated, true),
            _ => return Err(Error::Denied),
        };
        let book = self.read(expected)?;
        for r in book.rows.into_iter().rev() {
            if r.subject != subject || r.sense != sense { continue; }
            if r.graph_revision != grant.graph_revision { return Err(Error::Stale); }
            let evidence = r.witness.piece(s);
            if let Some(l) = link {
                if l.approved_revision != r.revision || l.witness != evidence {
                    return Err(Error::Stale);
                }
            } else {
                let f = if frontier.1 { Frontier::Job { validated: frontier.0, granted: true } }
                    else { Frontier::Reader { confirmed: frontier.0 } };
                // SDK enforces strict source index < confirmed/validated prefix.
                if !grant.plan.permits_prior(Purpose::TranslationOnly, &evidence, &target, f)
                    || (evidence.chapter_or_spine_occurrence, evidence.paragraph)
                        >= (target.chapter_or_spine_occurrence, target.paragraph)
                { continue; }
            }
            if r.expires_at <= now || (reviewed_only && r.witness.reviewed.is_none()) {
                return Ok(None);
            }
            return Ok(Some(Hint { fact: r.fact, locked: r.locked, revision: r.revision,
                evidence, span: r.witness.span, quote_hash: r.witness.quote_hash }));
        }
        Ok(None)
    }

    /// Trusted owner maintenance, usable after job expiry. Purge older versions
    /// of an expired assertion too, so an expired override cannot revive them.
    pub fn purge(&mut self, expected: Head, now: u64) -> Result<Head> {
        let mut book = self.read(expected)?;
        let mut expired = std::collections::BTreeMap::new();
        for r in &book.rows {
            if r.expires_at <= now { expired.insert((r.subject,r.sense),r.revision); }
        }
        if expired.is_empty() { return Ok(expected); }
        book.rows.retain(|r| expired.get(&(r.subject,r.sense)).is_none_or(|rev| r.revision > *rev));
        self.write(expected, book)
    }

    pub fn forget(&mut self, expected: Head) -> Result<Head> {
        // A valid head alone cannot authorize a tombstone in a different partition.
        self.read(expected)?;
        let next = Head { revision: expected.revision.checked_add(1).ok_or(Error::Limit)?,
                          digest: [0;32] };
        self.store.replace(&self.scope, expected, next, None)?;
        Ok(next)
    }
}

impl Book {
    fn append(&mut self, row: Row, review: Review) -> Result<bool> {
        if let Some(old) = self.rows.iter().rev()
            .find(|r| r.subject == row.subject && r.sense == row.sense)
        {
            if old.fact == row.fact && old.witness == row.witness && old.locked == row.locked
                && old.expires_at == row.expires_at && old.graph_revision == row.graph_revision
            {
                return Ok(false);
            }
            if !matches!(review, Review::UserCorrection) { return Err(Error::Conflict); }
        }
        if self.rows.len() >= 1024 { return Err(Error::Limit); }
        self.rows.push(row);
        Ok(true)
    }
}

/// Owner supplies a private, authenticated database location and a stable random
/// partition ID per scope incarnation. Only ciphertext and opaque CAS data persist.
/// The host must retain an independent trusted head for rollback protection.
pub struct SqliteCustody<'c> {
    connection: &'c rusqlite::Connection,
    partition: Digest,
    scope: Scope,
}

impl<'c> SqliteCustody<'c> {
    pub fn attach(connection: &'c rusqlite::Connection, partition: Digest,
                  scope: Scope) -> Result<Self> {
        if !scope.valid() || partition == [0;32] { return Err(Error::Invalid); }
        connection.execute_batch("CREATE TABLE IF NOT EXISTS translation_sealed_v1(
            partition BLOB PRIMARY KEY NOT NULL CHECK(length(partition)=32),
            revision INTEGER NOT NULL CHECK(revision>0),
            digest BLOB NOT NULL CHECK(length(digest)=32),
            payload BLOB CHECK(length(payload)<=16777216)
        ) WITHOUT ROWID;").map_err(|_| Error::Custody)?;
        Ok(Self { connection, partition, scope })
    }
}

impl Custody for SqliteCustody<'_> {
    fn load(&self, scope: &Scope) -> Result<(Head, Option<Vec<u8>>)> {
        use rusqlite::OptionalExtension;
        if scope != &self.scope { return Err(Error::Denied); }
        let row: Option<(u64, Vec<u8>, Option<Vec<u8>>)> = self.connection.query_row(
            "SELECT revision,digest,payload FROM translation_sealed_v1 WHERE partition=?1",
            [self.partition.as_slice()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        ).optional().map_err(|_| Error::Custody)?;
        match row {
            None => Ok((Head::EMPTY, None)),
            Some((revision, digest, bytes)) => Ok((Head {
                revision, digest: digest.try_into().map_err(|_| Error::Custody)?
            }, bytes)),
        }
    }

    fn replace(&mut self, scope: &Scope, expected: Head, next: Head,
               encrypted: Option<Vec<u8>>) -> Result<()> {
        use rusqlite::params;
        if scope != &self.scope { return Err(Error::Denied); }
        if expected.revision.checked_add(1) != Some(next.revision)
            || next.revision > i64::MAX as u64
            || encrypted.as_ref().map_or([0;32], |v| Digest::from(Sha256::digest(v))) != next.digest
        { return Err(Error::Invalid); }
        let n = if expected == Head::EMPTY {
            self.connection.execute(
                "INSERT INTO translation_sealed_v1(partition,revision,digest,payload)
                 VALUES(?1,?2,?3,?4) ON CONFLICT(partition) DO NOTHING",
                params![self.partition.as_slice(),next.revision,next.digest.as_slice(),encrypted])
        } else {
            self.connection.execute(
                "UPDATE translation_sealed_v1 SET revision=?2,digest=?3,payload=?4
                 WHERE partition=?1 AND revision=?5 AND digest=?6 AND payload IS NOT NULL",
                params![self.partition.as_slice(),next.revision,next.digest.as_slice(),encrypted,
                        expected.revision,expected.digest.as_slice()])
        }.map_err(|_| Error::Custody)?;
        if n == 1 { Ok(()) } else { Err(Error::Conflict) }
    }
}


/// Native Browser and Reader bridge. Construct inside the authenticated host
/// after resolving the live grant, series membership and owner custody.
/// Never expose these inputs as model or application IPC arguments.
pub mod native {
    use super::{Custody, Error, Frontier, Grant, Head, Hint, Link, Memory, PieceRef, Result, Scope};
    use super::review::{Approval, Confirmed, Settlement};

    /// The opt-in is scoped to one owner, device, profile and series.
    /// Work-level opt-in and all operation checks still apply through Grant.
    fn matches_series(custody: &Scope, destination: &Scope, series: u64) -> bool {
        series != 0 && custody.series == Some(series) && destination.series == Some(series)
            && custody.owner == destination.owner && custody.device == destination.device
            && custody.profile == destination.profile
    }

    pub struct SeriesMemory<'a, 'store, S> {
        memory: &'a mut Memory<'store, S>,
        series: u64,
    }

    /// Authenticated native IDs. The owner resolves instance and project
    /// independently of the page, provider account and any tab grouping.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct SeriesSelection {
        pub instance: u64,
        pub project: u64,
        pub series: u64,
    }

    /// Owner journal entry for the SOURCE vault. The owner allocates a
    /// distinct random partition, key and trusted head per namespace and
    /// scope incarnation. Resolve it independently of the live selection.
    pub struct SeriesPartition<'a> {
        pub selection: SeriesSelection,
        pub scope: &'a Scope,
        pub partition: super::Digest,
    }

    impl<'a, 'store, 'db> SeriesMemory<'a, 'store, super::SqliteCustody<'db>> {
        /// Native app entry point. Bind inside one authorized operation.
        /// None means off. For a linked edition the live selection belongs
        /// to the destination and must agree with the source journal.
        pub fn bind_selected(
            memory: &'a mut Memory<'store, super::SqliteCustody<'db>>,
            source: &SeriesPartition<'_>,
            live: Option<SeriesSelection>,
        ) -> Result<Self> {
            let selected = live.ok_or(Error::Denied)?;
            if selected.instance == 0 || selected.project == 0 || selected != source.selection
                || source.scope != &memory.scope || source.scope != &memory.store.scope
                || source.partition != memory.store.partition
            {
                return Err(Error::Denied);
            }
            Self::bind(memory, Some(selected.series))
        }
    }

    impl<'a, 'store, S: Custody> SeriesMemory<'a, 'store, S> {
        /// Lower-level binding for owners that already isolated their store
        /// by instance and project. SQLite app hosts use bind_selected.
        pub fn bind(memory: &'a mut Memory<'store, S>, opted_in_series: Option<u64>) -> Result<Self> {
            let series = opted_in_series.ok_or(Error::Denied)?;
            if !matches_series(&memory.scope, &memory.scope, series) {
                return Err(Error::Denied);
            }
            Ok(Self { memory, series })
        }

        /// Fetch one reviewed fact for the authorized sense. For a linked
        /// edition, reopen that edition's approved source occurrence locally.
        /// The callback returns the live identity and original run for witness
        /// validation. The run is dropped here and never included in the hint.
        pub fn hint(
            &self, grant: &Grant<'_>, expected: Head, now: u64, frontier: Frontier,
            link: Option<&Link>,
            reopen: impl FnOnce(PieceRef) -> Result<(PieceRef, String)>,
        ) -> Result<Option<Hint>> {
            if !matches_series(&self.memory.scope, grant.scope, self.series) {
                return Err(Error::Denied);
            }
            let hint = self.memory.lookup_inner(
                grant, expected, now, grant.target, grant.subject, grant.sense,
                frontier, link, true,
            )?;
            if let Some(hint) = &hint {
                let (current, run) = reopen(hint.evidence)?;
                hint.verify_source(current, &run)?;
            }
            Ok(hint)
        }

        /// Call within the owner's existing settlement transaction, after
        /// native slot and permit validation. Publish the resulting head and
        /// receipt in that transaction using the existing owner journal.
        pub fn retain(
            &mut self, expected: Head, now: u64, approval: &Approval<'_>,
            live: &Settlement<'_>, entries: Vec<Confirmed<'_>>,
        ) -> Result<Head> {
            if entries.iter().any(|entry| entry.grant.scope != &self.memory.scope) {
                return Err(Error::Denied);
            }
            self.memory.confirm_reviewed(expected, now, approval, live, entries)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn series_access_cannot_cross_owner_device_or_profile() {
            let scope = Scope {
                owner: 1, device: 2, profile: 3, series: Some(4), work: 5,
                edition: 6, source_revision: 7, incarnation: 8,
                source_locale: "ja".into(), target_locale: "de".into(),
            };
            let mut other_volume = Scope { work: 9, edition: 10, ..scope.clone() };
            assert!(matches_series(&scope, &other_volume, 4));
            assert!(!matches_series(&scope, &other_volume, 0));
            other_volume.series = Some(11);
            assert!(!matches_series(&scope, &other_volume, 4));
            other_volume.series = scope.series;
            other_volume.owner = 11;
            assert!(!matches_series(&scope, &other_volume, 4));
            other_volume.owner = scope.owner;
            other_volume.device = 11;
            assert!(!matches_series(&scope, &other_volume, 4));
            other_volume.device = scope.device;
            other_volume.profile = 11;
            assert!(!matches_series(&scope, &other_volume, 4));
        }
    }
}
