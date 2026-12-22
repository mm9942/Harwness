//! Preserved evidence of an incident. The owner chooses one closed object, the
//! host copies a bounded extract into a sealed store of its own and keeps an
//! unbroken history of every use. Nothing here runs the evidence, sends it
//! anywhere or needs more rights than the current account has.

mod collect;
mod export;
mod store;
#[cfg(test)]
pub(super) mod tests;

use std::{fs::File, path::Path};

use harw_protocol::dod::{FeedCursor, incident::IncidentRecord};
use harw_session_host::HostError;
use harw_types::{ContentDigest, NodeId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    Action, DodEvidenceAction, DodOccurrence, DodReview, Evidence, Frame, Result, Session,
    analysis::{self, LogStructure},
    assessment, commit, denied, digest,
    state::{Assignment, Duty, Grant, Locked, Principal, State, now},
};
use crate::{cli::DodEvidenceSelector, personal_uia_grant::require_delegate_owner};
use collect::{Approved, Collected};
use export::{Destination, ExportGrant};
use store::{MAX_CUSTODY, MAX_DISK, MAX_SNAPSHOTS, Store};

const MAX_CONTENT: usize = 128 << 10;
const MAX_EXAMINED: usize = 4;
const MAX_EXAMINED_BYTES: u64 = 256 << 10;
/// An incident record holds 64 rows and refuses an observation with more.
const MAX_REFERENCES: usize = 16;
const DAY_SECS: i64 = 86_400;

/// One preserved extract. Its content is sealed separately.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EvidenceSnapshot {
    /// Commits to every other field except the history.
    pub id: ContentDigest,
    pub node: NodeId,
    /// The boot while collecting. None is unknown and also named as a gap.
    pub boot: Option<String>,
    pub incident: ContentDigest,
    pub position: FeedCursor,
    pub record: ContentDigest,
    pub method: Method,
    pub observed_at: i64,
    pub tool_version: String,
    pub digest: ContentDigest,
    pub bytes: u64,
    pub gaps: Vec<Gap>,
    pub custody: Vec<CustodyEntry>,
    pub retain_until: i64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Method {
    FindingRecord,
    DefenseAudit,
    UnitLog {
        unit: String,
        since_unix: i64,
        until_unix: i64,
    },
    FileMetadata {
        path: String,
    },
}

/// Why a snapshot is incomplete. None of these is an empty result.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Gap {
    BootUnknown,
    SourceGap,
    Truncated,
    AccessLimited,
    NoEntries,
    ChangedWhileReading,
    HashOmitted,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CustodyEntry {
    pub event: CustodyEvent,
    pub at: i64,
    /// The enrolled membership of the owner device, not a name.
    pub actor: ContentDigest,
    /// The link before this one, for the first entry the snapshot id.
    pub previous: ContentDigest,
    pub link: ContentDigest,
}

/// `destination` is only a digest of the path.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum CustodyEvent {
    Collected,
    /// Without a result the parser gave no acceptable report.
    Examined {
        plan: ContentDigest,
        result: Option<LogStructure>,
    },
    ExportStarted {
        destination: ContentDigest,
    },
    Exported {
        destination: ContentDigest,
    },
    ExportUnconfirmed {
        destination: ContentDigest,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Removal {
    Expired,
    Deleted,
}

/// What remains of a removed snapshot. It names no path and no unit.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tombstone {
    pub id: ContentDigest,
    pub digest: ContentDigest,
    pub record: ContentDigest,
    pub removal: Removal,
    pub at: i64,
    /// None for an expiry, nobody asked for it.
    pub actor: Option<ContentDigest>,
    pub events: u32,
    pub last_link: ContentDigest,
}

impl CustodyEntry {
    fn new(
        previous: ContentDigest,
        event: CustodyEvent,
        at: i64,
        actor: ContentDigest,
    ) -> Result<Self> {
        let link = Self::linked(previous, &event, at, actor)?;
        Ok(Self {
            event,
            at,
            actor,
            previous,
            link,
        })
    }

    fn linked(
        previous: ContentDigest,
        event: &CustodyEvent,
        at: i64,
        actor: ContentDigest,
    ) -> Result<ContentDigest> {
        digest(&("harw.dod.evidence.custody.v1", previous, event, at, actor))
    }
}

impl EvidenceSnapshot {
    fn computed_id(&self) -> Result<ContentDigest> {
        digest(&(
            "harw.dod.evidence.v1",
            &self.node,
            &self.boot,
            self.incident,
            &self.position,
            self.record,
            &self.method,
            self.observed_at,
            &self.tool_version,
            self.digest,
            self.bytes,
            &self.gaps,
            self.retain_until,
        ))
    }

    /// Fixes the id and begins the history. `self` brings neither.
    fn begin(mut self, actor: ContentDigest) -> Result<Self> {
        self.id = self.computed_id()?;
        self.custody.clear();
        self.append(CustodyEvent::Collected, self.observed_at, actor)?;
        Ok(self)
    }

    fn append(&mut self, event: CustodyEvent, at: i64, actor: ContentDigest) -> Result<()> {
        if self.custody.len() >= MAX_CUSTODY {
            return Err(history_full());
        }
        let entry = CustodyEntry::new(self.last_link(), event, at, actor)?;
        self.custody.push(entry);
        Ok(())
    }

    fn last_link(&self) -> ContentDigest {
        self.custody.last().map_or(self.id, |entry| entry.link)
    }

    fn expired(&self, at: i64) -> bool {
        at >= self.retain_until
    }

    fn belongs_to(&self, evidence: &Evidence) -> bool {
        self.position == evidence.position && self.record == evidence.record
    }

    fn valid(&self, node: &NodeId) -> bool {
        let mut previous = self.id;
        self.computed_id().is_ok_and(|id| id == self.id)
            && self.node == *node
            && self.position.valid()
            && self.boot.as_deref().is_none_or(harw_dod_client::is_uuid_v4)
            && self.bytes <= MAX_CONTENT as u64
            && self.retain_until > self.observed_at
            && self.custody.len() <= MAX_CUSTODY
            && self
                .custody
                .first()
                .is_some_and(|entry| entry.event == CustodyEvent::Collected)
            && self.custody.iter().all(|entry| {
                let intact = entry.previous == previous
                    && CustodyEntry::linked(previous, &entry.event, entry.at, entry.actor)
                        .is_ok_and(|link| link == entry.link);
                previous = entry.link;
                intact
            })
    }
}

fn history_full() -> HostError {
    denied("Der Verlauf dieses Belegs ist voll. Nur Löschen ist noch möglich.")
}

fn exact(id: &str) -> Result<ContentDigest> {
    id.parse::<ContentDigest>()
        .ok()
        .filter(|digest| digest.to_string() == id)
        .ok_or_else(|| denied("Der Beleg benötigt seine exakte ID."))
}

/// An examination uses the stored evidence and starts an analysis job.
pub(super) fn examines(action: &Action) -> bool {
    matches!(
        action,
        Action::Evidence {
            action: DodEvidenceAction::Examine { .. }
        }
    )
}

/// The normal check of an owner command. An examination needs both duties.
pub(super) fn entitled<'a>(
    assignment: &'a Assignment,
    principal: &Principal,
    action: &Action,
    at: i64,
) -> Result<&'a Grant> {
    let grant = assignment.authorize(principal, action, at)?;
    if examines(action) && !grant.has(Duty::Analyze) {
        return Err(HostError::Revoked);
    }
    Ok(grant)
}

pub(super) fn run(session: &Session<'_>, action: &DodEvidenceAction) -> Result<Value> {
    // A crashed analysis can leave evidence in the clear.
    let cleared =
        session.locked(|locked| Ok(analysis::discard_leftovers(locked.remote).unwrap_or(false)))?;
    let mut view = match action {
        DodEvidenceAction::List => {
            session.locked(|locked| list(locked.remote, &locked.principal))?
        }
        DodEvidenceAction::Collect {
            occurrence,
            selector,
            since,
            until,
            retain_days,
            review,
        } => {
            let request = Request {
                selector,
                since: since.as_deref(),
                until: until.as_deref(),
                retain_days: *retain_days,
            };
            collect(session, occurrence, &request, review)?
        }
        DodEvidenceAction::Examine {
            occurrence, review, ..
        } => analysis::run(session, occurrence, review)?,
        DodEvidenceAction::Export { id, to, review } => export(session, id, to, review)?,
        DodEvidenceAction::Delete { id, review } => delete(session, id, review)?,
    };
    view["temporary_copies"] = json!(if cleared { "cleared" } else { "unknown" });
    Ok(view)
}

fn list(remote: &File, principal: &Principal) -> Result<Value> {
    let Some(stored) = Store::read(remote, principal)? else {
        return Ok(json!({
            "state":"evidence_listed", "snapshots":[], "removed":[], "omitted_removed":0,
            "disk_bytes":0, "disk_limit_bytes":MAX_DISK,
        }));
    };
    // Opening removes what has expired. Another writer only delays that.
    let store = match Store::open(remote, principal) {
        Err(HostError::Busy(_)) => stored,
        other => other?,
    };
    let at = now();
    let snapshots: Vec<_> = store
        .snapshots()
        .iter()
        .map(|snapshot| {
            let mut view = json!(snapshot);
            view["incomplete"] = json!(!snapshot.gaps.is_empty());
            view["expired"] = json!(snapshot.expired(at));
            view
        })
        .collect();
    Ok(json!({
        "state":"evidence_listed", "snapshots":snapshots, "removed":store.removed(),
        "omitted_removed":store.omitted_removed(),
        "removal_confirmed":store.swept(),
        "disk_bytes":store.usage()?, "disk_limit_bytes":MAX_DISK,
    }))
}

struct Request<'a> {
    selector: &'a DodEvidenceSelector,
    since: Option<&'a str>,
    until: Option<&'a str>,
    retain_days: u16,
}

/// The state after a confirmed evidence command. Its new revision uses up the
/// confirmation.
fn advanced(locked: &Locked<'_>) -> Result<State> {
    let mut next = locked.current.clone();
    next.revision = locked.current.next_revision()?.get();
    Ok(next)
}

/// Records the finding in its incident, like the command `observe`.
fn observe(
    locked: &Locked<'_>,
    occurrence: &DodOccurrence,
    frame: &Frame,
    evidence: &Evidence,
) -> Result<Value> {
    let action = Action::Observe(occurrence.clone());
    assessment::present(locked, &action, frame, evidence, None)
}

fn incident(locked: &Locked<'_>, evidence: &Evidence) -> Result<Option<IncidentRecord>> {
    Ok(assessment::recorded(locked)?.into_iter().find(|record| {
        record
            .occurrence(&evidence.position, evidence.record)
            .is_some()
    }))
}

/// Checks the space for one more snapshot without creating a store.
fn available(locked: &Locked<'_>) -> Result<u64> {
    if Store::read(locked.remote, &locked.principal)?.is_none() {
        return Ok(0);
    }
    let store = Store::open(locked.remote, &locked.principal)?;
    store.room(MAX_CONTENT)?;
    store.usage()
}

fn collect(
    session: &Session<'_>,
    occurrence: &DodOccurrence,
    request: &Request<'_>,
    review: &DodReview,
) -> Result<Value> {
    let (state, frame, evidence) = session.acquire(occurrence)?;
    let approved = Approved::resolve(request.selector, request.since, request.until)?;
    let (mut view, incident, next) = session.locked(|locked| {
        let assignment = session.require(&locked, &state)?;
        frame.revalidate(&assignment.source)?;
        observe(&locked, occurrence, &frame, &evidence)?;
        let incident = incident(&locked, &evidence)?
            .ok_or_else(|| denied("Ohne gespeicherten Vorfall wird kein Beleg gesichert."))?
            .id;
        let used = available(&locked)?;
        if review.confirm.is_some() {
            session.target.require_new_work()?;
        }
        let next = advanced(&locked)?;
        let details = json!({
            "selector":approved.describe()?, "incident":incident,
            "occurrence":evidence.position, "finding_id":evidence.finding,
            "record_digest":evidence.record, "retain_days":request.retain_days,
            "limits":{
                "content_bytes":MAX_CONTENT, "snapshots":MAX_SNAPSHOTS, "disk_bytes":MAX_DISK,
            },
            "stored":"encrypted_on_this_device", "executed":false, "leaves_store":false,
            "defense_authority":false,
        });
        let mut view = commit(&locked, next.clone(), "evidence_collect", review, details)?;
        // Outside of the confirmation, an expiry can change it at any time.
        view["disk_bytes"] = json!(used);
        Ok((view, incident, next))
    })?;
    if review.confirm.is_none() {
        return Ok(view);
    }

    // The confirmation is used up from here on. Reading takes no lock, and a
    // crash or refusal leaves no snapshot instead of a second attempt.
    let method = approved.method();
    let Collected {
        content,
        observed_at,
        tool_version,
        mut gaps,
    } = approved.read(&frame, &evidence)?;
    let boot = collect::boot();
    if boot.is_none() {
        gaps.push(Gap::BootUnknown);
    }
    session.locked(|locked| {
        let assignment = session.require(&locked, &next)?;
        frame.revalidate(&assignment.source)?;
        let snapshot = EvidenceSnapshot {
            id: incident,
            node: locked.principal.assistant.coordinator.node.clone(),
            boot,
            incident,
            position: evidence.position.clone(),
            record: evidence.record,
            method,
            observed_at,
            tool_version,
            digest: ContentDigest::of(&content),
            bytes: content.len() as u64,
            gaps,
            custody: Vec::new(),
            retain_until: observed_at
                .saturating_add(i64::from(request.retain_days).saturating_mul(DAY_SECS)),
        }
        .begin(locked.principal.membership)?;
        let id = snapshot.id;
        let mut store = Store::open(locked.remote, &locked.principal)?;
        store.add(snapshot.clone(), &content)?;
        view["disk_bytes"] = json!(store.usage().ok());
        drop(store);
        // Stored now. Whatever fails below must not look like a refusal.
        let referenced = observe(&locked, occurrence, &frame, &evidence)
            .ok()
            .filter(|seen| seen["incident"].get("state").is_none())
            .and_then(|_| self::incident(&locked, &evidence).ok().flatten())
            .map(|record| record.evidence.iter().any(|item| item.digest == id));
        view["state"] = json!("evidence_stored");
        view["snapshot"] = json!(snapshot);
        view["incomplete"] = json!(!snapshot.gaps.is_empty());
        view["incident_reference"] = json!(referenced);
        Ok(view)
    })
}

fn export(session: &Session<'_>, id: &str, to: &Path, review: &DodReview) -> Result<Value> {
    let id = exact(id)?;
    session.locked(|locked| {
        session.require(&locked, &locked.current)?;
        require_delegate_owner(session.target.remote_dir(), session.target.member())?;
        let destination = Destination::open(to, &session.home)?;
        let mut store = existing(&locked)?;
        let snapshot = store.snapshot(id)?;
        if snapshot.custody.len() + export::EVENTS > MAX_CUSTODY {
            return Err(history_full());
        }
        let content = snapshot.digest;
        let details = json!({
            "id":id, "content_digest":content, "bytes":snapshot.bytes,
            "incomplete":!snapshot.gaps.is_empty(), "file":destination.describe()?,
            "encrypted":false, "leaves_store":true, "sent":false,
        });
        if review.confirm.is_some() {
            session.target.require_new_work()?;
        }
        let next = advanced(&locked)?;
        let mut view = commit(&locked, next, "evidence_export", review, details)?;
        if review.confirm.is_none() {
            return Ok(view);
        }
        let grant = ExportGrant {
            id,
            digest: content,
            destination,
        };
        export::export(&mut store, grant, locked.principal.membership)?;
        view["state"] = json!("evidence_exported");
        Ok(view)
    })
}

/// Only takes something back, so it asks for no duty and no assignment.
fn delete(session: &Session<'_>, id: &str, review: &DodReview) -> Result<Value> {
    let id = exact(id)?;
    session.locked(|locked| {
        let mut store = existing(&locked)?;
        let snapshot = store.snapshot(id)?;
        let details = json!({
            "id":id, "content_digest":snapshot.digest, "record_digest":snapshot.record,
            "incident":snapshot.incident, "bytes":snapshot.bytes, "tombstone_kept":true,
            "notice":"Sicherungen und das Dateisystem können alte verschlüsselte Blöcke noch enthalten.",
        });
        let next = advanced(&locked)?;
        let mut view = commit(&locked, next, "evidence_delete", review, details)?;
        if review.confirm.is_none() {
            return Ok(view);
        }
        let removed = store.remove(id, locked.principal.membership)?;
        view["state"] = json!(if removed {
            "evidence_deleted"
        } else {
            "removal_unconfirmed"
        });
        Ok(view)
    })
}

fn existing(locked: &Locked<'_>) -> Result<Store> {
    Store::read(locked.remote, &locked.principal)?.ok_or(HostError::NotFound)?;
    Store::open(locked.remote, &locked.principal)
}

/// Counts for the overview. Zero only if there is no store, never for one
/// which cannot be read.
pub(super) fn summary(locked: &Locked<'_>) -> Value {
    let at = now();
    let counted = Store::read(locked.remote, &locked.principal).and_then(|store| {
        let Some(store) = store else {
            return Ok((0, 0, 0, 0));
        };
        let expired = store.snapshots().iter().filter(|row| row.expired(at));
        Ok((
            store.snapshots().len(),
            expired.count(),
            store.removed().len() as u64 + u64::from(store.omitted_removed()),
            store.usage()?,
        ))
    });
    match counted {
        Ok((snapshots, expired, removed, bytes)) => json!({
            "snapshots":snapshots, "expired":expired, "removed":removed,
            "disk_bytes":bytes, "disk_limit_bytes":MAX_DISK,
        }),
        Err(_) => json!({"state":"unknown"}),
    }
}

/// One line for the incident record. It commits to a snapshot or to one
/// analysis of it.
pub(super) struct Reference {
    pub digest: ContentDigest,
    pub observed_unix: i64,
    pub incomplete: bool,
    pub analysis: bool,
}

/// The preserved evidence of the incident with this finding, newest first. An
/// observation replaces the list in the record, so it needs them every time.
pub(super) fn references(locked: &Locked<'_>, evidence: &Evidence) -> Result<Vec<Reference>> {
    let Some(store) = Store::read(locked.remote, &locked.principal)? else {
        return Ok(Vec::new());
    };
    let record = incident(locked, evidence)?;
    let at = now();
    let mut rows = Vec::new();
    for snapshot in store.snapshots() {
        let same_incident = record.as_ref().is_some_and(|record| {
            record.id == snapshot.incident || record.absorbed.contains(&snapshot.incident)
        });
        if snapshot.expired(at) || !(same_incident || snapshot.belongs_to(evidence)) {
            continue;
        }
        let incomplete = !snapshot.gaps.is_empty();
        rows.push(Reference {
            digest: snapshot.id,
            observed_unix: snapshot.observed_at,
            incomplete,
            analysis: false,
        });
        for entry in &snapshot.custody {
            if let CustodyEvent::Examined {
                plan,
                result: Some(result),
            } = &entry.event
            {
                rows.push(Reference {
                    digest: digest(&("harw.dod.evidence.analysis.v1", snapshot.id, plan, result))?,
                    observed_unix: entry.at,
                    incomplete: incomplete || result.unreadable > 0 || result.withheld > 0,
                    analysis: true,
                });
            }
        }
    }
    rows.sort_by_key(|row| (std::cmp::Reverse(row.observed_unix), row.digest));
    rows.truncate(MAX_REFERENCES);
    Ok(rows)
}

/// Checked contents for one analysis of exactly this finding. Takes no lock,
/// because the job rereads them right before its start.
pub(super) fn opened(
    remote: &File,
    principal: &Principal,
    evidence: &Evidence,
    ids: &[String],
) -> Result<Vec<(EvidenceSnapshot, Zeroizing<Vec<u8>>)>> {
    let mut wanted = Vec::new();
    for id in ids {
        let id = exact(id)?;
        if wanted.contains(&id) || wanted.len() == MAX_EXAMINED {
            return Err(denied(
                "Eine Analyse umfasst höchstens vier verschiedene Belege.",
            ));
        }
        wanted.push(id);
    }
    if wanted.is_empty() {
        return Err(denied("Eine Analyse benötigt mindestens einen Beleg."));
    }
    let store = Store::read(remote, principal)?.ok_or(HostError::NotFound)?;
    let mut total = 0_u64;
    let mut rows = Vec::new();
    for id in wanted {
        let snapshot = store.snapshot(id)?;
        if !snapshot.belongs_to(evidence) {
            return Err(denied("Der Beleg gehört nicht zu diesem Befund."));
        }
        if snapshot.custody.len() >= MAX_CUSTODY {
            return Err(history_full());
        }
        total = total.saturating_add(snapshot.bytes);
        if total > MAX_EXAMINED_BYTES {
            return Err(denied(
                "Die gewählten Belege sind für eine Analyse zu groß.",
            ));
        }
        rows.push(store.open_readonly(id)?);
    }
    Ok(rows)
}

/// Adds one finished analysis to the history of every examined snapshot and
/// returns them in the same order. No results mean that the parser failed.
pub(super) fn examined(
    locked: &Locked<'_>,
    ids: &[ContentDigest],
    plan: ContentDigest,
    results: Option<&[LogStructure]>,
) -> Result<Vec<EvidenceSnapshot>> {
    if results.is_some_and(|rows| rows.len() != ids.len()) {
        return Err(HostError::Revoked);
    }
    let events = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let result = results.and_then(|rows| rows.get(index).copied());
            (*id, CustodyEvent::Examined { plan, result })
        })
        .collect();
    let mut store = Store::open(locked.remote, &locked.principal)?;
    store.append(events, locked.principal.membership)?;
    ids.iter().map(|id| store.snapshot(*id).cloned()).collect()
}
