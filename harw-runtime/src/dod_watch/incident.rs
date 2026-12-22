//! The private store of incident records. One owner has one file, so joining
//! records, retention and compare-and-swap each replace the whole state at
//! once. It lies in the directory of its caller, because the DoD owner daemon
//! can run as another user. Facts come only from the host. An assistant can
//! only append a proposal, never a phase, approval, readback or receipt.

mod facts;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, TryLockError};
use std::io::{self, Read as _};
use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
use std::path::Path;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    same_file_at, write_atomic_at_with_outcome,
};
use harw_protocol::dod::containment_plan::ContainmentPlan;
use harw_protocol::dod::incident::{
    CandidateEntry, ContainmentReadback, EvidenceRef, FactRevisions, FindingOccurrence,
    IncidentAssessment, IncidentGrouping, IncidentHypothesis, IncidentPhase, IncidentReceipt,
    IncidentRecord, IncidentReview, MAX_ABSORBED, MAX_INCIDENT_ASSESSMENTS,
    MAX_INCIDENT_CANDIDATES, MAX_INCIDENT_EVIDENCE, MAX_INCIDENT_OCCURRENCES,
    MAX_INCIDENT_RECEIPTS, MAX_INCIDENT_REVIEWS, RecoveryPlanRef, SecurityActionCandidate,
    confirms, containment_state,
};
use harw_types::{ContentDigest, NodeId, dod_audit::DefenseAction};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::private;
pub use facts::{IncidentFacts, ObservedGrouping};

const VERSION: u8 = 1;
const MAX_INCIDENTS: usize = 64;
const MAX_BYTES: usize = 8 * 1024 * 1024;
/// A settled record may make room for a new one only after this time.
const KEEP_SECS: i64 = 90 * 24 * 60 * 60;

/// Fixed reasons without an id, path or finding text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncidentError {
    /// Unreadable, damaged or not private. The file was not replaced.
    Storage,
    /// Another writer holds the store. Nothing was written.
    Busy,
    /// The record changed since it was read.
    Conflict,
    /// The proposal was made for other facts or its time is over.
    Stale,
    Refused,
    /// Only entries that must be kept remain.
    Full,
    /// The write is visible but may not survive a crash. It is not repeated.
    Uncertain,
}

impl fmt::Display for IncidentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Storage => "incident store is not safely readable or writable",
            Self::Busy => "incident store is busy",
            Self::Conflict => "incident record changed since it was read",
            Self::Stale => "incident proposal no longer matches the current facts",
            Self::Refused => "incident change was refused",
            Self::Full => "incident store is full",
            Self::Uncertain => "incident store durability is uncertain",
        })
    }
}

impl std::error::Error for IncidentError {}

impl From<io::Error> for IncidentError {
    fn from(_: io::Error) -> Self {
        Self::Storage
    }
}

type Result<T> = std::result::Result<T, IncidentError>;

fn clock() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// The next value of a counter. An exhausted one never repeats a revision.
fn next(counter: u64) -> Result<u64> {
    counter.checked_add(1).ok_or(IncidentError::Refused)
}

/// The store of one owner on one node inside a private directory.
pub struct IncidentOwner {
    directory: File,
    owner: ContentDigest,
    node: NodeId,
    name: String,
}

/// One record as it was last read or written through this handle.
pub struct OwnedIncident<'a> {
    owner: &'a IncidentOwner,
    record: IncidentRecord,
}

impl OwnedIncident<'_> {
    #[must_use]
    pub fn record(&self) -> &IncidentRecord {
        &self.record
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    incidents: Vec<IncidentRecord>,
}

impl IncidentOwner {
    /// Creates no file. `directory` must be private to the current user.
    ///
    /// # Errors
    /// `Storage` for a directory which others can access.
    pub fn open(directory: &File, owner: ContentDigest, node: NodeId) -> Result<Self> {
        let directory = directory.try_clone()?;
        private(&directory)?;
        Ok(Self {
            directory,
            owner,
            node,
            name: format!("dod-incidents-{owner}.json"),
        })
    }

    /// Only a missing file is an empty store.
    fn load(&self) -> Result<Document> {
        let path = Path::new(&self.name);
        let file = match open_beneath(self.directory.as_fd(), path, OpenMode::read_only()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Document {
                    version: VERSION,
                    incidents: Vec::new(),
                });
            }
            other => other?,
        };
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES
            || file.metadata()?.nlink() != 1
            || !same_file_at(self.directory.as_fd(), path, &file)?
        {
            return Err(IncidentError::Storage);
        }
        serde_json::from_slice::<Document>(&bytes)
            .ok()
            .filter(|document| document.valid(self))
            .ok_or(IncidentError::Storage)
    }

    /// The writer lock lasts as long as the returned file. It is only tried.
    fn lock(&self) -> Result<File> {
        let name = format!("{}.lock", self.name);
        let path = Path::new(&name);
        let lock = open_beneath(
            self.directory.as_fd(),
            path,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => IncidentError::Busy,
            TryLockError::Error(_) => IncidentError::Storage,
        })?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(self.directory.as_fd(), path, &lock)? {
            return Err(IncidentError::Storage);
        }
        Ok(lock)
    }

    /// The caller holds the lock and loaded `document` under it.
    fn save(&self, document: &Document) -> Result<()> {
        if !document.valid(self) {
            return Err(IncidentError::Refused);
        }
        let bytes = serde_json::to_vec(document).map_err(|_| IncidentError::Refused)?;
        if bytes.len() > MAX_BYTES {
            return Err(IncidentError::Full);
        }
        match write_atomic_at_with_outcome(
            self.directory.as_fd(),
            OsStr::new(&self.name),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(IncidentError::Uncertain),
        }
    }
}

impl Document {
    fn valid(&self, owner: &IncidentOwner) -> bool {
        let mut ids = BTreeSet::new();
        self.version == VERSION
            && self.incidents.len() <= MAX_INCIDENTS
            && self.incidents.iter().all(|record| {
                record.owner == owner.owner
                    && record.node == owner.node
                    && std::iter::once(&record.id)
                        .chain(&record.absorbed)
                        .all(|id| ids.insert(*id))
                    && record.valid()
            })
    }

    /// The stored record, only while it is exactly the one the caller holds.
    fn held(&mut self, held: &IncidentRecord, expected: u64) -> Result<&mut IncidentRecord> {
        self.incidents
            .iter_mut()
            .find(|record| **record == *held && record.revision == expected)
            .ok_or(IncidentError::Conflict)
    }

    /// Drops one record to make room. A record with an open proposal or a
    /// needed receipt goes only when it is old and settled.
    fn evict(&mut self, at: i64) -> Result<()> {
        let idle = |record: &IncidentRecord| {
            record.recovery.is_none()
                && !record
                    .receipts
                    .iter()
                    .any(|receipt| record.referenced(receipt))
                && !record
                    .candidates
                    .iter()
                    .any(|entry| record.phase(entry, at).open() && !record.stale(entry, at))
        };
        let settled = |record: &IncidentRecord| {
            at.saturating_sub(record.updated_unix) > KEEP_SECS
                && !record.receipts.iter().any(IncidentReceipt::unresolved)
                && !record
                    .candidates
                    .iter()
                    .any(|entry| record.phase(entry, at) == IncidentPhase::Uncertain)
        };
        let index = self
            .oldest(idle)
            .or_else(|| self.oldest(settled))
            .ok_or(IncidentError::Full)?;
        self.incidents.remove(index);
        Ok(())
    }

    fn oldest(&self, eligible: impl Fn(&IncidentRecord) -> bool) -> Option<usize> {
        self.incidents
            .iter()
            .enumerate()
            .filter(|(_, record)| eligible(record))
            .min_by_key(|(_, record)| record.updated_unix)
            .map(|(index, _)| index)
    }
}

/// Reads one record without a lock. The id of a record that was joined into
/// another one resolves to the surviving record.
///
/// # Errors
/// `Storage` when the store exists but is not safely readable.
pub fn read_incident(
    owner: &IncidentOwner,
    id: ContentDigest,
) -> Result<Option<OwnedIncident<'_>>> {
    Ok(owner
        .load()?
        .incidents
        .into_iter()
        .find(|record| record.id == id || record.absorbed.contains(&id))
        .map(|record| OwnedIncident { owner, record }))
}

/// Reads all records without a lock.
///
/// # Errors
/// `Storage` when the store exists but is not safely readable.
pub fn read_incidents(owner: &IncidentOwner) -> Result<Vec<IncidentRecord>> {
    Ok(owner.load()?.incidents)
}

/// Adds one verified observation to its incident and joins records which a
/// group connects. Host only: no field of `facts` may come from an assistant.
///
/// # Errors
/// Nothing is stored except for `Uncertain`.
pub fn record_incident(owner: &IncidentOwner, facts: IncidentFacts) -> Result<OwnedIncident<'_>> {
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let at = facts.observed_unix;
    let id = facts.incident_id(owner)?;
    let (mut matches, others): (Vec<_>, Vec<_>) = document
        .incidents
        .into_iter()
        .partition(|record| facts.belongs_to(record, id));
    document.incidents = others;
    matches.sort_by_key(|record| (record.opened_unix, record.id));
    let mut matches = matches.into_iter();
    let record = if let Some(before) = matches.next() {
        let mut record = before.clone();
        let mut joined = false;
        for other in matches {
            join(&mut record, other)?;
            joined = true;
        }
        if joined {
            // Moves every counter past all joined ones, so each proposal
            // that is still open becomes stale.
            record.facts = FactRevisions {
                finding: next(record.facts.finding)?,
                record: next(record.facts.record)?,
                target: next(record.facts.target)?,
            };
            while record.candidates.len() > MAX_INCIDENT_CANDIDATES {
                drop_candidate(&mut record, at)?;
            }
        }
        observe(&mut record, facts)?;
        if !joined {
            record.facts = moved(&before, &record)?;
        }
        record.revision = next(record.revision)?;
        record
    } else {
        if document.incidents.len() >= MAX_INCIDENTS {
            document.evict(at)?;
        }
        let mut record = IncidentRecord {
            version: 1,
            id,
            owner: owner.owner,
            node: owner.node.clone(),
            epoch: facts.epoch.clone(),
            grouping: IncidentGrouping::Unknown,
            revision: 1,
            facts: FactRevisions::FIRST,
            opened_unix: at,
            updated_unix: at,
            occurrences: Vec::new(),
            omitted_occurrences: 0,
            containment: None,
            evidence: Vec::new(),
            counterevidence: Vec::new(),
            hypotheses: Vec::new(),
            candidates: Vec::new(),
            assessments: Vec::new(),
            receipts: Vec::new(),
            omitted_receipts: 0,
            recovery: None,
            containment_plan: None,
            reviews: Vec::new(),
            absorbed: Vec::new(),
        };
        observe(&mut record, facts)?;
        record
    };
    document.incidents.push(record.clone());
    owner.save(&document)?;
    Ok(OwnedIncident { owner, record })
}

/// Appends a proposal, which stays a proposal. An equivalent open one is
/// returned instead of a second entry.
///
/// # Errors
/// `Conflict` when the record moved on, `Stale` when only the proposal did,
/// and `Refused` for evidence which the record does not hold.
pub fn append_candidate(
    record: &mut OwnedIncident<'_>,
    expected_revision: u64,
    candidate: SecurityActionCandidate,
) -> Result<ContentDigest> {
    let owner = record.owner;
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let stored = document.held(&record.record, expected_revision)?;
    let at = clock();
    if !candidate.valid() || at < candidate.created_unix {
        return Err(IncidentError::Refused);
    }
    if candidate.incident != stored.id
        || candidate.service_epoch != stored.epoch
        || candidate.bound != stored.facts
        || at >= candidate.deadline_unix
        || !stored
            .occurrence(&candidate.position, candidate.record_digest)
            .is_some_and(|occurrence| {
                occurrence.finding_id == candidate.finding_id
                    && occurrence.target == candidate.target
                    && occurrence.boot == candidate.boot
            })
    {
        return Err(IncidentError::Stale);
    }
    // The proposal may be more careful than the record. It cannot call a gap
    // complete or an observation newer, or give a time to one without a time.
    let known = |named: &[EvidenceRef], held: &[EvidenceRef]| {
        named.iter().all(|item| {
            held.iter().any(|other| {
                other.same(item)
                    && (item.incomplete || !other.incomplete)
                    && item.observed_unix <= other.observed_unix
            })
        })
    };
    if !known(&candidate.evidence, &stored.evidence)
        || !known(&candidate.counterevidence, &stored.counterevidence)
    {
        return Err(IncidentError::Refused);
    }
    if let Some(entry) = stored.candidates.iter().find(|entry| {
        entry.candidate.equivalent(&candidate)
            && stored.phase(entry, at).open()
            && !stored.stale(entry, at)
    }) {
        return Ok(entry.candidate.id);
    }
    if stored.candidates.len() >= MAX_INCIDENT_CANDIDATES {
        drop_candidate(stored, at)?;
    }
    let id = candidate.id;
    stored.revision = next(stored.revision)?;
    stored.updated_unix = stored.updated_unix.max(at);
    stored.candidates.push(CandidateEntry {
        candidate,
        appended_revision: stored.revision,
        handed_over_unix: None,
    });
    let written = stored.clone();
    owner.save(&document)?;
    record.record = written;
    Ok(id)
}

/// Adds one assessment of the exact current facts. It moves no fact counter,
/// so open proposals stay current, and it proves nothing.
///
/// # Errors
/// `Conflict` when the record moved on, `Stale` for other facts or an unknown
/// occurrence, and `Refused` for an invalid assessment.
pub fn append_assessment(
    record: &mut OwnedIncident<'_>,
    expected_revision: u64,
    assessment: IncidentAssessment,
) -> Result<()> {
    let owner = record.owner;
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let stored = document.held(&record.record, expected_revision)?;
    let at = clock();
    if !assessment.valid() || at < assessment.created_unix {
        return Err(IncidentError::Refused);
    }
    if assessment.bound != stored.facts
        || stored
            .occurrence(&assessment.position, assessment.record_digest)
            .is_none()
    {
        return Err(IncidentError::Stale);
    }
    stored.revision = next(stored.revision)?;
    stored.updated_unix = stored.updated_unix.max(at);
    stored.assessments.push(assessment);
    trim_assessments(stored);
    let written = stored.clone();
    owner.save(&document)?;
    record.record = written;
    Ok(())
}

/// Names the current recovery plan of an incident. It moves no fact counter and
/// proves nothing. The same plan is written once.
///
/// # Errors
/// `Stale` for an unknown incident and `Refused` for an older plan.
pub fn record_recovery(
    owner: &IncidentOwner,
    incident: ContentDigest,
    plan: RecoveryPlanRef,
) -> Result<()> {
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let stored = document
        .incidents
        .iter_mut()
        .find(|record| record.id == incident)
        .ok_or(IncidentError::Stale)?;
    if stored.recovery.as_ref() == Some(&plan) {
        return Ok(());
    }
    if plan.revision == 0
        || stored
            .recovery
            .as_ref()
            .is_some_and(|old| old.revision > plan.revision)
    {
        return Err(IncidentError::Refused);
    }
    stored.recovery = Some(plan);
    stored.revision = next(stored.revision)?;
    stored.updated_unix = stored.updated_unix.max(clock());
    owner.save(&document)
}

/// Keeps the latest containment plan for review and returns it as stored. It
/// moves no fact counter and approves nothing.
///
/// # Errors
/// `Conflict` when the record moved on, `Stale` for other facts or an unknown
/// target, `Refused` for an invalid plan.
pub fn record_containment(
    record: &mut OwnedIncident<'_>,
    expected_revision: u64,
    plan: ContainmentPlan,
) -> Result<ContainmentPlan> {
    let owner = record.owner;
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let stored = document.held(&record.record, expected_revision)?;
    let at = clock();
    if plan.stale(stored.facts, at)
        || plan.target.is_some_and(|target| {
            !stored
                .occurrences
                .iter()
                .any(|row| row.target == Some(target))
        })
    {
        return Err(IncidentError::Stale);
    }
    let plan = plan
        .following(stored.containment_plan.as_ref())
        .filter(ContainmentPlan::valid)
        .ok_or(IncidentError::Refused)?;
    stored.containment_plan = Some(plan.clone());
    stored.revision = next(stored.revision)?;
    stored.updated_unix = stored.updated_unix.max(at);
    let written = stored.clone();
    owner.save(&document)?;
    record.record = written;
    Ok(plan)
}

/// Adds one attributed second opinion. It moves no fact counter and proves
/// nothing. The same work is written once.
///
/// # Errors
/// `Stale` for an unknown incident and `Refused` for an invalid review.
pub fn append_review(
    owner: &IncidentOwner,
    incident: ContentDigest,
    review: IncidentReview,
) -> Result<()> {
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let stored = document
        .incidents
        .iter_mut()
        .find(|record| record.id == incident || record.absorbed.contains(&incident))
        .ok_or(IncidentError::Stale)?;
    if stored
        .reviews
        .iter()
        .any(|held| held.contribution == review.contribution)
    {
        return Ok(());
    }
    let at = clock();
    if !review.valid() || at < review.created_unix || review.revision > stored.revision {
        return Err(IncidentError::Refused);
    }
    stored.revision = next(stored.revision)?;
    stored.updated_unix = stored.updated_unix.max(at);
    stored.reviews.push(review);
    trim_reviews(stored);
    owner.save(&document)
}

/// Notes once that a proposal reached the owner, after checking it against the
/// current facts and time again. This approves nothing.
///
/// # Errors
/// `Stale` for a proposal on other facts, `Refused` for an unknown one and for
/// one which already has a receipt.
pub fn hand_over(
    record: &mut OwnedIncident<'_>,
    expected_revision: u64,
    candidate: ContentDigest,
    at: i64,
) -> Result<SecurityActionCandidate> {
    let owner = record.owner;
    let _lock = owner.lock()?;
    let mut document = owner.load()?;
    let stored = document.held(&record.record, expected_revision)?;
    // An earlier time from the caller cannot extend a deadline.
    let at = at.max(clock());
    let index = stored
        .candidates
        .iter()
        .position(|entry| entry.candidate.id == candidate)
        .ok_or(IncidentError::Refused)?;
    let entry = &stored.candidates[index];
    if stored.stale(entry, at) {
        return Err(IncidentError::Stale);
    }
    if !stored.phase(entry, at).open() {
        return Err(IncidentError::Refused);
    }
    let handed = entry.candidate.clone();
    if entry.handed_over_unix.is_some() {
        return Ok(handed);
    }
    stored.candidates[index].handed_over_unix = Some(at);
    stored.revision = next(stored.revision)?;
    stored.updated_unix = stored.updated_unix.max(at);
    let written = stored.clone();
    owner.save(&document)?;
    record.record = written;
    Ok(handed)
}

impl IncidentFacts {
    /// The id of a new record for these facts. The dispatcher number always
    /// appears together with its epoch.
    fn incident_id(&self, owner: &IncidentOwner) -> Result<ContentDigest> {
        const DOMAIN: &str = "harw.dod.incident.v1";
        let (scope, node, epoch) = (owner.owner, &owner.node, &self.epoch);
        let bytes = match &self.grouping {
            ObservedGrouping::Group { number, .. } => {
                serde_json::to_vec(&(DOMAIN, scope, node, epoch, "group", number))
            }
            ObservedGrouping::Unknown | ObservedGrouping::Ungrouped => {
                let row = &self.occurrence;
                serde_json::to_vec(&(
                    DOMAIN,
                    scope,
                    node,
                    epoch,
                    "finding",
                    &row.position,
                    row.record_digest,
                ))
            }
        };
        bytes
            .map(|bytes| ContentDigest::of(&bytes))
            .map_err(|_| IncidentError::Refused)
    }

    fn belongs_to(&self, record: &IncidentRecord, id: ContentDigest) -> bool {
        let row = &self.occurrence;
        // The id already names this epoch and group or this exact occurrence.
        if record.id == id
            || record.absorbed.contains(&id)
            || record
                .occurrence(&row.position, row.record_digest)
                .is_some()
        {
            return true;
        }
        let ObservedGrouping::Group { number, members } = &self.grouping else {
            return false;
        };
        let same_group = matches!(
            &record.grouping,
            IncidentGrouping::Group { epoch, number: other }
                if *epoch == self.epoch && other == number
        );
        same_group
            || (record.epoch == self.epoch
                && record
                    .occurrences
                    .iter()
                    .any(|row| members.contains(&row.finding_id)))
    }
}

/// Moves everything of `other` into the surviving `record`.
fn join(record: &mut IncidentRecord, other: IncidentRecord) -> Result<()> {
    record.absorbed.push(other.id);
    record.absorbed.extend(other.absorbed);
    if record.absorbed.len() > MAX_ABSORBED {
        return Err(IncidentError::Full);
    }
    record.revision = record.revision.max(other.revision);
    record.facts = FactRevisions {
        finding: record.facts.finding.max(other.facts.finding),
        record: record.facts.record.max(other.facts.record),
        target: record.facts.target.max(other.facts.target),
    };
    record.updated_unix = record.updated_unix.max(other.updated_unix);
    let omitted = |a: u32, b: u32| a.checked_add(b).ok_or(IncidentError::Refused);
    record.omitted_occurrences = omitted(record.omitted_occurrences, other.omitted_occurrences)?;
    record.omitted_receipts = omitted(record.omitted_receipts, other.omitted_receipts)?;
    if matches!(other.grouping, IncidentGrouping::Group { .. })
        && !matches!(record.grouping, IncidentGrouping::Group { .. })
    {
        record.grouping = other.grouping;
    }
    for row in other.occurrences {
        if record
            .occurrence(&row.position, row.record_digest)
            .is_none()
        {
            record.occurrences.push(row);
        }
    }
    add_evidence(&mut record.evidence, other.evidence);
    add_evidence(&mut record.counterevidence, other.counterevidence);
    for receipt in other.receipts {
        add_receipt(&mut record.receipts, receipt);
    }
    record.candidates.extend(other.candidates);
    record.assessments.extend(other.assessments);
    trim_assessments(record);
    for review in other.reviews {
        if !record
            .reviews
            .iter()
            .any(|held| held.contribution == review.contribution)
        {
            record.reviews.push(review);
        }
    }
    trim_reviews(record);
    record.recovery = record.recovery.or(other.recovery);
    record.containment_plan = record.containment_plan.take().or(other.containment_plan);
    Ok(())
}

/// Keeps the newest assessments, oldest first.
fn trim_assessments(record: &mut IncidentRecord) {
    record.assessments.sort_by_key(|entry| entry.created_unix);
    let extra = record
        .assessments
        .len()
        .saturating_sub(MAX_INCIDENT_ASSESSMENTS);
    record.assessments.drain(..extra);
}

/// Keeps the newest reviews, oldest first.
fn trim_reviews(record: &mut IncidentRecord) {
    record.reviews.sort_by_key(|entry| entry.created_unix);
    let extra = record.reviews.len().saturating_sub(MAX_INCIDENT_REVIEWS);
    record.reviews.drain(..extra);
}

/// Applies one observation without moving any counter.
fn observe(record: &mut IncidentRecord, facts: IncidentFacts) -> Result<()> {
    let IncidentFacts {
        epoch,
        grouping,
        occurrence,
        containment,
        evidence,
        counterevidence,
        hypotheses,
        receipts,
        observed_unix,
    } = facts;
    if containment.as_ref().is_some_and(|sample| {
        occurrence.target.map(|target| target.to_string()).as_ref() != Some(&sample.target_digest)
    }) {
        return Err(IncidentError::Refused);
    }
    record.epoch = epoch;
    record.updated_unix = record.updated_unix.max(observed_unix);
    record.containment = containment;
    match grouping {
        ObservedGrouping::Group { number, .. } => {
            record.grouping = IncidentGrouping::Group {
                epoch: record.epoch.clone(),
                number,
            };
        }
        ObservedGrouping::Ungrouped if record.grouping == IncidentGrouping::Unknown => {
            record.grouping = IncidentGrouping::Ungrouped;
        }
        ObservedGrouping::Ungrouped | ObservedGrouping::Unknown => {}
    }
    place(record, occurrence)?;

    let used = |select: fn(&CandidateEntry) -> &Vec<EvidenceRef>| -> Vec<EvidenceRef> {
        record
            .candidates
            .iter()
            .rev()
            .flat_map(select)
            .cloned()
            .collect()
    };
    let supporting = used(|entry| &entry.candidate.evidence);
    let contradicting = used(|entry| &entry.candidate.counterevidence);
    record.evidence = renewed(evidence, &record.evidence, &hypotheses, &supporting)?;
    record.counterevidence = renewed(
        counterevidence,
        &record.counterevidence,
        &hypotheses,
        &contradicting,
    )?;
    record.hypotheses = hypotheses;

    let before = record.receipts.clone();
    for mut receipt in receipts {
        if !names(record, &receipt) {
            continue;
        }
        // Only the sample below can confirm a receipt.
        if let IncidentReceipt::Defense { readback, .. } = &mut receipt {
            *readback = None;
        }
        add_receipt(&mut record.receipts, receipt);
    }
    confirm(record);
    retain_receipts(record, &before)
}

/// Adds the occurrence or refreshes the stored one. A binding that was known
/// for the same record digest is never lost again.
fn place(record: &mut IncidentRecord, new: FindingOccurrence) -> Result<()> {
    let position = new.position.clone();
    let digest = new.record_digest;
    match record
        .occurrences
        .iter_mut()
        .find(|row| row.is(&position, digest))
    {
        Some(row) => {
            if row.finding_id != new.finding_id {
                return Err(IncidentError::Refused);
            }
            *row = FindingOccurrence {
                boot: new.boot.clone().or_else(|| row.boot.clone()),
                target: new.target.or(row.target),
                process: new.process.or(row.process),
                ..new
            };
        }
        None => record.occurrences.push(new),
    }
    while record.occurrences.len() > MAX_INCIDENT_OCCURRENCES {
        let index = record
            .occurrences
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                !row.is(&position, digest)
                    && !record.candidates.iter().any(|entry| {
                        row.is(&entry.candidate.position, entry.candidate.record_digest)
                    })
            })
            .min_by_key(|(_, row)| row.observed_unix)
            .map(|(index, _)| index)
            .ok_or(IncidentError::Full)?;
        record.occurrences.remove(index);
        record.omitted_occurrences = record
            .omitted_occurrences
            .checked_add(1)
            .ok_or(IncidentError::Refused)?;
    }
    Ok(())
}

fn add_evidence(list: &mut Vec<EvidenceRef>, new: Vec<EvidenceRef>) {
    for item in new {
        if !list.iter().any(|held| held.same(&item)) {
            list.push(item);
        }
    }
}

/// The new list, followed by older entries which a hypothesis or a candidate
/// still names. `used` starts with the newest candidate. Each candidate has its
/// own copy, so the bound may cut off the oldest ones.
fn renewed(
    new: Vec<EvidenceRef>,
    old: &[EvidenceRef],
    hypotheses: &[IncidentHypothesis],
    used: &[EvidenceRef],
) -> Result<Vec<EvidenceRef>> {
    let mut list = Vec::new();
    add_evidence(&mut list, new);
    if list.len() > MAX_INCIDENT_EVIDENCE {
        return Err(IncidentError::Refused);
    }
    let named = old.iter().filter(|item| {
        hypotheses.iter().any(|hypothesis| {
            hypothesis.supporting.contains(&item.digest)
                || hypothesis.contradicting.contains(&item.digest)
        })
    });
    let kept = used
        .iter()
        .filter_map(|item| old.iter().find(|held| held.same(item)));
    add_evidence(&mut list, named.chain(kept).cloned().collect());
    list.truncate(MAX_INCIDENT_EVIDENCE);
    Ok(list)
}

/// Whether a receipt names an occurrence of this record.
fn names(record: &IncidentRecord, receipt: &IncidentReceipt) -> bool {
    record.occurrences.iter().any(|row| match receipt {
        IncidentReceipt::Defense { row: defense, .. } => row.record_digest == defense.record_digest,
        IncidentReceipt::Answer { receipt } => {
            let ticket = &receipt.request.ticket;
            row.finding_id == ticket.finding_id
                && row.record_digest.to_string() == ticket.record_digest
        }
        IncidentReceipt::Running {
            epoch, finding_id, ..
        } => record.epoch == *epoch && row.finding_id == *finding_id,
        IncidentReceipt::Terminal {
            position,
            record_digest,
            ..
        } => row.is(position, *record_digest),
    })
}

/// Adds a receipt under its own key. A settled outcome never becomes
/// unresolved again and a readback stays.
fn add_receipt(list: &mut Vec<IncidentReceipt>, new: IncidentReceipt) {
    use IncidentReceipt::{Answer, Defense, Running, Terminal};
    let settles = !new.unresolved();
    for held in list.iter_mut() {
        let replaceable = settles || held.unresolved();
        match (held, &new) {
            (
                Defense { row, readback },
                Defense {
                    row: other,
                    readback: seen,
                },
            ) if row.record_digest == other.record_digest
                && row.action == other.action
                && row.issued_unix == other.issued_unix =>
            {
                if replaceable {
                    row.outcome = other.outcome;
                }
                *readback = readback.or(*seen);
                return;
            }
            (Answer { receipt }, Answer { receipt: other })
                if receipt.request.request_id == other.request.request_id =>
            {
                return;
            }
            (
                Running {
                    epoch, sequence, ..
                },
                Running {
                    epoch: other_epoch,
                    sequence: other,
                    ..
                },
            ) if epoch == other_epoch && sequence == other => return,
            (
                Terminal {
                    position,
                    record_digest,
                    disposition,
                    ..
                },
                Terminal {
                    position: other,
                    record_digest: other_digest,
                    disposition: end,
                    ..
                },
            ) if position == other => {
                if record_digest == other_digest {
                    disposition.clone_from(end);
                }
                return;
            }
            _ => {}
        }
    }
    list.push(new);
}

/// Attaches the current sample to each receipt of the same target whose aim it
/// shows. The sample is independent of the enforcement journal.
fn confirm(record: &mut IncidentRecord) {
    let IncidentRecord {
        receipts,
        occurrences,
        containment: Some(sample),
        ..
    } = record
    else {
        return;
    };
    for receipt in receipts {
        let IncidentReceipt::Defense {
            row,
            readback: readback @ None,
        } = receipt
        else {
            continue;
        };
        let target = occurrences
            .iter()
            .filter(|occurrence| occurrence.record_digest == row.record_digest)
            .filter_map(|occurrence| occurrence.target)
            .find(|target| target.to_string() == sample.target_digest);
        let observed = match row.action {
            DefenseAction::IsolateNetwork | DefenseAction::LiftIsolation => {
                sample.network_observed_unix
            }
            DefenseAction::Freeze | DefenseAction::Thaw | DefenseAction::KillProcessTree => {
                Some(sample.observed_unix)
            }
        };
        if let Some((target, observed_unix)) = target.zip(observed)
            && confirms(row.action, row.issued_unix, sample)
        {
            *readback = Some(ContainmentReadback {
                target,
                observed_unix,
            });
        }
    }
}

fn retain_receipts(record: &mut IncidentRecord, before: &[IncidentReceipt]) -> Result<()> {
    let first = record.omitted_receipts == 0;
    while record.receipts.len() > MAX_INCIDENT_RECEIPTS {
        let time = |receipt: &IncidentReceipt| match receipt {
            IncidentReceipt::Defense { row, .. } => row.issued_unix,
            IncidentReceipt::Answer { receipt } => receipt.accepted_unix,
            IncidentReceipt::Running { at_unix, .. } => *at_unix,
            IncidentReceipt::Terminal {
                position,
                record_digest,
                ..
            } => record
                .occurrence(position, *record_digest)
                .map_or(0, |row| row.observed_unix),
        };
        let index = record
            .receipts
            .iter()
            .enumerate()
            .filter(|(_, receipt)| !record.referenced(receipt))
            .min_by_key(|(_, receipt)| time(receipt))
            .map(|(index, _)| index)
            .ok_or(IncidentError::Full)?;
        let dropped = record.receipts.remove(index);
        // The source page can offer a dropped receipt again. Once something is
        // missing, only a receipt that was stored is certainly a new loss.
        if first || before.contains(&dropped) {
            record.omitted_receipts = record
                .omitted_receipts
                .checked_add(1)
                .ok_or(IncidentError::Refused)?;
        }
    }
    Ok(())
}

/// Drops the oldest stale proposal for which no receipt exists.
fn drop_candidate(record: &mut IncidentRecord, at: i64) -> Result<()> {
    let index = record
        .candidates
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            record.stale(entry, at)
                && !record
                    .receipts
                    .iter()
                    .any(|receipt| record.uses(&entry.candidate, receipt))
        })
        .min_by_key(|(_, entry)| entry.candidate.created_unix)
        .map(|(index, _)| index)
        .ok_or(IncidentError::Full)?;
    record.candidates.remove(index);
    Ok(())
}

/// The counters after an observation. Times alone move none of them.
fn moved(before: &IncidentRecord, after: &IncidentRecord) -> Result<FactRevisions> {
    let untargeted = |record: &IncidentRecord| -> Vec<FindingOccurrence> {
        record
            .occurrences
            .iter()
            .map(|row| FindingOccurrence {
                target: None,
                ..row.clone()
            })
            .collect()
    };
    let finding = before.epoch != after.epoch
        || (before.grouping != after.grouping
            && matches!(after.grouping, IncidentGrouping::Group { .. }))
        || untargeted(before) != untargeted(after);
    let state = |record: &IncidentRecord| record.containment.as_ref().map(containment_state);
    let target = before.target() != after.target()
        || state(before) != state(after)
        || before.occurrences.iter().any(|row| {
            after
                .occurrence(&row.position, row.record_digest)
                .is_some_and(|new| new.target != row.target)
        });
    // An entry that merely left the bounded source page is no new fact.
    let added = |old: &[EvidenceRef], new: &[EvidenceRef]| {
        new.iter()
            .any(|item| !old.iter().any(|held| held.same(item)))
    };
    let record = finding
        || target
        || added(&before.evidence, &after.evidence)
        || added(&before.counterevidence, &after.counterevidence)
        || before.hypotheses != after.hypotheses
        || before.receipts != after.receipts;
    let step = |counter: u64, changed: bool| {
        if changed { next(counter) } else { Ok(counter) }
    };
    Ok(FactRevisions {
        finding: step(before.facts.finding, finding)?,
        record: step(before.facts.record, record)?,
        target: step(before.facts.target, target)?,
    })
}
