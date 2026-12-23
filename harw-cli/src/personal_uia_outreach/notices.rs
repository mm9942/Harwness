//! Durable notices for all devices of the owner. A device needs its own local
//! release to read or acknowledge them. Content is shown only while the device
//! and grant that wrote it are still authorized.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use harw_config::UiLanguage;
use harw_fsutil::open_dir_at;
use harw_node_listener::DeviceRegistry;
use harw_protocol::{
    PortError,
    dod::incident::IncidentRecord,
    uia::{
        ASSISTANT_NOTICES_PAGE_TEXT_BYTES, AssistantCapability, AssistantInstanceRef,
        AssistantNoticeKind, AssistantNoticeRow, AssistantNoticeSource,
        AssistantNoticesAction as Action, AssistantNoticesReply as Reply,
        AssistantNoticesRequest as Request, AssistantNoticesResult as Outcome,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantInteractionReceipt, AssistantNotebookWitness,
    AssistantNoticesProvider, HostError, SessionHost,
    membership::{UserMembershipResolver as _, VerifiedUserMembership},
    uia_catalog::PersonalUiaRecord,
    uia_grants::{PersonalUiaGrantState, PersonalUiaGrantStore, UNTIL_REVOKED},
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, ImpactSeverity, PermissionTier, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    authority::SecurityWriter,
    inbox::{self, Body, ReadState, Reminders},
    owner,
    policy::{Opening, Outbox, State},
    remote::{Visit, fresh, snapshot},
    storage::{self, Journal, Transaction, invalid},
};
use crate::{
    admin::membership::Registry,
    personal_uia_grant::require_delegate_owner,
    personal_uia_lifecycle::hosted_here,
    personal_uia_workbench::setup::{Source, identity},
};

pub(crate) use super::driver::security_tick as report_security;
pub(crate) use super::work::{notice_id as work_notice_id, reported, tick as report_work};

/// Bound into every stored notice release. Never change it.
pub(super) const RELEASE: &str = "harw.personal-uia.notices.release/v1";
const REVIEW: SignedDuration = SignedDuration::from_secs(90);
/// The content of a notice never changes. Withdrawal removes it.
const REVISION: u64 = 1;
/// Assignments of one assistant with the duty to report incidents.
const MAX_NOTIFYING: usize = 64;
const MAX_REPORTED: usize = 256;

/// The exact authorized writer and occasion. The caller holds its owner,
/// epoch, catalog and grant guards, as the workbench scheduler does.
pub(crate) struct Writer<'a> {
    pub dir: &'a File,
    pub record: &'a PersonalUiaRecord,
    pub member: &'a VerifiedUserMembership,
    pub grant_revision: NonZeroU64,
    /// None means the notice has no due time.
    pub due: Option<Timestamp>,
    /// Time of the event. A retry passes the same value.
    pub created_at: Timestamp,
    /// Last instant at which this publication may be retried.
    pub retry_until: Timestamp,
}

/// The only write entry for notices of every kind. Repeating the same call is
/// safe. The same key with other content is refused.
pub(crate) fn enqueue(
    writer: &Writer<'_>,
    kind: AssistantNoticeKind,
    dedup_key: &WorkId,
    source: Option<AssistantNoticeSource>,
    text: &str,
    expires_at: Option<Timestamp>,
) -> Result<(), HostError> {
    inbox::publish(writer, kind, dedup_key, source, text, expires_at)
}

/// Observation time and sequence of one occurrence.
type Observed = (i64, u64);

/// Which security incidents were reported. An occurrence is entered before its
/// message, so a lost or unclear delivery is never repeated.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SecurityNotices {
    /// Assignments with the duty and when it was first seen here. Only later
    /// occurrences are news.
    since: BTreeMap<ContentDigest, i64>,
    /// Oldest entry first.
    reported: Vec<ReportedIncident>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReportedIncident {
    incident: ContentDigest,
    /// The newest reported occurrence.
    at: Observed,
}

impl ReportedIncident {
    /// A joined record keeps only one id, the others are absorbed.
    fn names(&self, record: &IncidentRecord) -> bool {
        self.incident == record.id || record.absorbed.contains(&self.incident)
    }
}

impl Journal for SecurityNotices {
    const PURPOSE: &'static str = "security-notices";
    const FILE: &'static str = "security-notices-v1.sealed";
    const LOCK: &'static str = ".security-notices.lock";

    fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        self.since.len() <= MAX_NOTIFYING
            && self.reported.len() <= MAX_REPORTED
            && self.reported.iter().all(|row| ids.insert(row.incident))
    }
}

impl SecurityNotices {
    /// Follow the current duties and return whether anything changed. A duty
    /// given again starts anew. One beyond the limit has no start and reports
    /// nothing.
    pub(super) fn align(&mut self, ids: &[ContentDigest], now: Timestamp) -> bool {
        let before = self.since.len();
        self.since.retain(|id, _| ids.contains(id));
        let mut changed = self.since.len() != before;
        for id in ids {
            if self.since.len() < MAX_NOTIFYING && !self.since.contains_key(id) {
                self.since.insert(*id, now.as_second());
                changed = true;
            }
        }
        changed
    }

    pub(super) fn since(&self, id: ContentDigest) -> Option<i64> {
        self.since.get(&id).copied()
    }

    /// Whether any occurrence of this incident was reported.
    pub(super) fn known(&self, record: &IncidentRecord) -> bool {
        self.reported.iter().any(|row| row.names(record))
    }

    /// Whether this or a later occurrence of the incident was reported.
    pub(super) fn settled(&self, record: &IncidentRecord, at: Observed) -> bool {
        self.reported
            .iter()
            .any(|row| row.names(record) && at <= row.at)
    }

    /// Reserve an occurrence. The returned list is only for [`Self::restore`].
    pub(super) fn enter(&mut self, record: &IncidentRecord, at: Observed) -> Vec<ReportedIncident> {
        let before = self.reported.clone();
        self.reported.retain(|row| !row.names(record));
        self.reported.push(ReportedIncident {
            incident: record.id,
            at,
        });
        let excess = self.reported.len().saturating_sub(MAX_REPORTED);
        self.reported.drain(..excess);
        before
    }

    /// Only after a delivery which certainly wrote nothing.
    pub(super) fn restore(&mut self, before: Vec<ReportedIncident>) {
        self.reported = before;
    }
}

/// One optional message about a security incident. It names only the severity
/// and links to the incident, never a rule, host, path or finding text.
pub(super) struct SecurityNotice {
    pub(super) id: WorkId,
    incident: ContentDigest,
    text: String,
}

impl SecurityNotice {
    /// `severity` belongs to a verified finding of the assignment. The record
    /// can span findings outside of it. `changed` is a later occurrence of an
    /// incident that was already reported.
    pub(super) fn of(
        record: &PersonalUiaRecord,
        incident: &IncidentRecord,
        severity: ImpactSeverity,
        at: Observed,
        changed: bool,
        language: UiLanguage,
    ) -> Result<Self, HostError> {
        let digest = super::digest(&(
            "harw.personal-uia.security-notice/v1",
            &record.instance,
            incident.id,
            at,
        ))?;
        let (key, english) = if changed {
            (
                "uia_notices.security_changed",
                "There is a new finding for a security incident I already reported. Severity: {severity}. This is a suspicion, not a confirmed attack. Open the incident for details.",
            )
        } else {
            (
                "uia_notices.security_new",
                "A new security incident was recorded in the area I watch for you. Severity: {severity}. This is a suspicion, not a confirmed attack. Open the incident for details.",
            )
        };
        let (label, fallback) = match severity {
            ImpactSeverity::Info => ("uia_defense.severity_info", "Information"),
            ImpactSeverity::Low => ("uia_defense.severity_low", "Low"),
            ImpactSeverity::Medium => ("uia_defense.severity_medium", "Medium"),
            ImpactSeverity::High => ("uia_defense.severity_high", "High"),
            ImpactSeverity::Critical => ("uia_defense.severity_critical", "Critical"),
        };
        let label = tr_for(language, label, fallback);
        Ok(Self {
            id: WorkId::try_from_str(format!("security-{digest}")).map_err(|_| invalid())?,
            incident: incident.id,
            text: tr_args_for(language, key, english, &[("severity", label)]),
        })
    }

    /// The caller reserved the occurrence before. Only `Busy` proves that
    /// nothing was written, and nothing retries this by itself.
    pub(super) fn publish(
        &self,
        writer: &SecurityWriter<'_>,
        member: &VerifiedUserMembership,
    ) -> Result<(), HostError> {
        let now = Timestamp::now();
        enqueue(
            &Writer {
                dir: writer.dir,
                record: writer.record,
                member,
                grant_revision: writer.grant.revision,
                due: None,
                created_at: now,
                retry_until: now.checked_add(REVIEW).map_err(|_| invalid())?,
            },
            AssistantNoticeKind::Security,
            &self.id,
            Some(AssistantNoticeSource::Incident {
                id: self.incident.to_string(),
            }),
            &self.text,
            None,
        )
    }
}

/// Each instance comes with its pinned private directory and that path.
pub(crate) fn install(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>, PathBuf)>,
) -> Result<(), HostError> {
    let identity = identity(pinned)?;
    let mut sources = HashMap::new();
    for (instance, directory, path) in instances {
        let source = Source {
            home: home.to_owned(),
            remote: remote.to_owned(),
            profile: profile.to_owned(),
            identity,
            instance: instance.clone(),
            directory,
        };
        if sources.insert(instance, (source, path)).is_some() {
            return Err(HostError::Revoked);
        }
    }
    host.install_persistent_uia_notices(Arc::new(Fleet(sources)))
}

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);
type Writers = BTreeMap<ContentDigest, NonZeroU64>;

struct Fleet(HashMap<AssistantInstanceRef, (Source, PathBuf)>);

impl AssistantNoticesProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let (source, instance) = self
            .0
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let visit = Visit {
            source,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        execute(&visit, instance, request, attached)
    }
}

fn execute(
    visit: &Visit<'_>,
    instance: &Path,
    request: &Request,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    request.validate().map_err(|_| HostError::Revoked)?;
    if !attached()
        || request.instance != visit.source.instance
        || request.grant_revision != visit.revision
        || request.definition != visit.record.definition
        || request.config_revision != visit.record.config_revision
    {
        return Err(HostError::Revoked);
    }
    visit.current()?;
    // Never create a journal or even a lock file for an unenrolled device.
    let journal = storage::read::<Reminders>(&visit.source.directory, &visit.record.instance)?;
    let sharing_revision = enrollment(visit, &journal, request.sharing_revision)?;
    let started = Instant::now();
    let now = Timestamp::now();
    let until = now
        .checked_add(REVIEW)
        .map_err(|_| HostError::Revoked)?
        .min(visit.expires_at);
    let live = || attached() && visit.current().is_ok() && fresh(started, now, until);
    let call = Call {
        visit,
        instance,
        writers: writers(visit.source, visit.record)?,
        now,
        until,
        live: &live,
    };
    let answer = match &request.action {
        Action::Page {
            after,
            limit,
            unread_only,
        } => call.page(&journal, after.as_deref(), *limit, *unread_only)?,
        Action::Acknowledge { id, revision } => {
            call.acknowledge(&journal, sharing_revision, id, *revision)?
        }
    };
    let reply = Reply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: visit.revision,
        sharing_revision,
        checked_at: now,
        expires_at: until,
        result: answer.result,
    };
    reply
        .validate_for(request)
        .map_err(|_| HostError::Revoked)?;
    let witness = Witness {
        source: visit.source.clone(),
        member: visit.member.clone(),
        record: visit.record.clone(),
        reminders: answer.reminders,
        outbox: answer.outbox,
        writers: call.writers,
        started,
        checked: now,
        until,
    };
    if !live() {
        return Err(HostError::Revoked);
    }
    Ok((reply, Box::new(witness)))
}

/// The current release of exactly this device, grant and catalog entry.
fn enrollment(
    visit: &Visit<'_>,
    journal: &Reminders,
    expected: Option<NonZeroU64>,
) -> Result<NonZeroU64, HostError> {
    let row = journal
        .sharing
        .iter()
        .find(|row| {
            row.device == visit.member.device
                && row.expires_at == visit.expires_at
                && expected.is_none_or(|revision| row.revision == revision)
        })
        .ok_or(HostError::Revoked)?;
    if !visit.released(RELEASE, row.binding, row.epoch)? {
        return Err(HostError::Revoked);
    }
    Ok(row.revision)
}

/// Current grant revision of every device that may still write for this owner.
fn writers(source: &Source, record: &PersonalUiaRecord) -> Result<Writers, HostError> {
    authorized_writers(source, record)?
        .into_iter()
        .map(|(member, grant)| Ok((owner(record, &member)?, grant.revision)))
        .collect()
}

/// Every device that may currently write for this owner, with its grant.
/// It takes no grant lock, because the host guard already holds that one. A
/// failed read ends the visit and never looks like a withdrawn source.
pub(super) fn authorized_writers(
    source: &Source,
    record: &PersonalUiaRecord,
) -> Result<Vec<(VerifiedUserMembership, PersonalUiaGrantState)>, HostError> {
    let scan = DeviceRegistry::new(&source.remote)
        .scan_bounded(1024 * 1024)
        .map_err(|_| invalid())?;
    if !scan.rejected.is_empty() {
        return Err(invalid());
    }
    let registry = Arc::new(Registry::open(source.remote.clone()).map_err(|_| invalid())?);
    let grants = PersonalUiaGrantStore::from_maintenance_directory(
        open_dir_at(source.directory.as_fd(), Path::new("grants"))?,
        record.instance.clone(),
        record.coordinator_node.clone(),
        record.coordinator_key,
        registry.clone(),
    )?
    .with_floor(crate::personal_uia_provision::open_private(
        &source
            .remote
            .join(crate::personal_uia_provision::STORE)
            .join("catalog"),
    )?)?;
    let scope = &record.instance.scope;
    let now = Timestamp::now();
    let mut writers = Vec::new();
    for row in &scan.records {
        if row.revoked || row.tenant != scope.tenant {
            continue;
        }
        let Some(grant) = grants.administrative_state(&row.device)? else {
            continue;
        };
        if grant.revoked
            || now >= grant.expires_at
            || !grant
                .capabilities
                .contains(&AssistantCapability::ReadConversation)
            || !grant
                .capabilities
                .contains(&AssistantCapability::SendMessage)
            || grant.node != row.node_id
            || (grant.expires_at == UNTIL_REVOKED && row.tier != PermissionTier::Owner)
        {
            continue;
        }
        let member = VerifiedUserMembership {
            user_id: scope.user_id.clone(),
            tenant: scope.tenant.clone(),
            device: row.device.clone(),
            node: grant.node.clone(),
            key_fingerprint: grant.key_fingerprint,
            issued_revision: grant.membership_revision,
        };
        if registry.binding_is_current(&member)? {
            writers.push((member, grant));
        }
    }
    Ok(writers)
}

fn authorized(writers: &Writers, owner: ContentDigest, revision: NonZeroU64) -> bool {
    writers.get(&owner) == Some(&revision)
}

/// The delivery pointer of a published opening. A receipt that does not belong
/// to its own occurrence means a damaged journal.
fn published<'a>(
    record: &PersonalUiaRecord,
    row: &'a Opening,
) -> Result<Option<&'a AssistantInteractionReceipt>, HostError> {
    let State::Published { receipt } = &row.state else {
        return Ok(None);
    };
    if receipt.id != AssistantInteractionReceipt::event_id(record, row.occurrence)? {
        return Err(invalid());
    }
    Ok(Some(receipt))
}

fn find_opening(
    record: &PersonalUiaRecord,
    outbox: &Outbox,
    id: &str,
) -> Result<Option<usize>, HostError> {
    let found = outbox.events.iter().position(
        |row| matches!(&row.state, State::Published { receipt } if receipt.id.as_str() == id),
    );
    if let Some(index) = found {
        published(record, &outbox.events[index])?;
    }
    Ok(found)
}

/// Place of a notice in the list. It stays valid after its row was retired.
type Position = (Timestamp, ContentDigest);

fn cursor((created_at, order): Position) -> String {
    format!("{}_{order}", created_at.as_nanosecond())
}

fn position(cursor: &str) -> Result<Position, HostError> {
    let parse = || {
        let (time, order) = cursor.split_once('_')?;
        let time = Timestamp::from_nanosecond(time.parse().ok()?).ok()?;
        Some((time, order.parse().ok()?))
    };
    parse().ok_or_else(|| HostError::Protocol("Ungültige Position der Hinweisliste.".into()))
}

enum Content<'a> {
    Stored(&'a Body),
    Opening(&'a AssistantInteractionReceipt),
}

struct Entry<'a> {
    position: Position,
    /// Without its text, which is loaded only for the returned page.
    row: AssistantNoticeRow,
    content: Content<'a>,
}

impl<'a> Entry<'a> {
    fn open(&self) -> bool {
        !self.row.protected && self.row.acknowledged_at.is_none()
    }

    /// The opening whose text this row still needs from the transcript.
    fn transcript(&self) -> Option<&'a AssistantInteractionReceipt> {
        match self.content {
            Content::Opening(receipt) if !self.row.protected => Some(receipt),
            _ => None,
        }
    }
}

/// All notices of the owner, newest first.
struct Board<'a> {
    rows: Vec<Entry<'a>>,
    /// False when a notice could not be read, so that a count is unknown.
    complete: bool,
}

impl<'a> Board<'a> {
    fn new(
        record: &PersonalUiaRecord,
        journal: &'a Reminders,
        outbox: Option<&'a Outbox>,
        writers: &Writers,
        now: Timestamp,
    ) -> Self {
        let mut board = Self {
            rows: Vec::new(),
            complete: outbox.is_some(),
        };
        for event in &journal.events {
            let Some(body) = &event.body else { continue };
            let kind = body.kind.unwrap_or(AssistantNoticeKind::Reminder);
            let protected = !authorized(writers, event.owner, body.grant_revision);
            let has_due = kind == AssistantNoticeKind::Reminder || body.due < body.created_at;
            board.add(
                AssistantNoticeRow {
                    id: event.id.as_str().to_owned(),
                    revision: REVISION,
                    kind,
                    created_at: body.created_at,
                    due_at: has_due.then_some(body.due),
                    expires_at: body.expires_at,
                    acknowledged_at: None,
                    protected,
                    title: None,
                    text: None,
                    source: body.source.clone().filter(|_| !protected),
                },
                &event.delivery,
                Content::Stored(body),
                now,
            );
        }
        for row in outbox.into_iter().flat_map(|outbox| &outbox.events) {
            let receipt = match published(record, row) {
                Ok(Some(receipt)) => receipt,
                Ok(None) => continue,
                Err(_) => {
                    board.complete = false;
                    continue;
                }
            };
            let grant = &row.authorization;
            let protected = !authorized(writers, grant.owner, grant.send_revision);
            board.add(
                AssistantNoticeRow {
                    id: receipt.id.as_str().to_owned(),
                    revision: REVISION,
                    kind: AssistantNoticeKind::Outreach,
                    created_at: receipt.recorded_at,
                    due_at: None,
                    expires_at: None,
                    acknowledged_at: None,
                    protected,
                    title: None,
                    text: None,
                    source: (!protected).then(|| AssistantNoticeSource::Message {
                        item: receipt.id.clone(),
                    }),
                },
                &row.delivery,
                Content::Opening(receipt),
                now,
            );
        }
        board
            .rows
            .sort_unstable_by(|a, b| b.position.cmp(&a.position));
        board
    }

    fn add(
        &mut self,
        mut row: AssistantNoticeRow,
        delivery: &ReadState,
        content: Content<'a>,
        now: Timestamp,
    ) {
        // The clock was set back. Such a row cannot be shown truthfully.
        if row.created_at > now {
            self.complete = false;
            return;
        }
        row.acknowledged_at = delivery.read_at().map(|at| at.clamp(row.created_at, now));
        self.rows.push(Entry {
            position: (row.created_at, ContentDigest::of(row.id.as_bytes())),
            row,
            content,
        });
    }

    /// `openings` returns the texts of the given receipts in the same order.
    /// If it cannot, the page is filled without readable openings and the count
    /// is unknown, so that a damaged or long transcript never hides reminders.
    fn page(
        self,
        after: Option<&str>,
        limit: u8,
        unread_only: bool,
        openings: impl FnOnce(&[&AssistantInteractionReceipt]) -> Result<Vec<String>, HostError>,
    ) -> Result<Outcome, HostError> {
        let after = after.map(position).transpose()?;
        let open = self.rows.iter().filter(|entry| entry.open()).count();
        let mut unread = if self.complete {
            Some(u32::try_from(open).map_err(|_| invalid())?)
        } else {
            None
        };
        let limit = usize::from(limit);
        let mut picked = self.rows;
        picked.retain(|entry| {
            after.is_none_or(|after| entry.position < after) && (!unread_only || entry.open())
        });

        // The transcript is read once from its start.
        let mut receipts: Vec<_> = picked
            .iter()
            .take(limit)
            .filter_map(Entry::transcript)
            .collect();
        receipts.sort_unstable_by_key(|receipt| receipt.sequence);
        let mut texts = BTreeMap::new();
        if !receipts.is_empty() {
            match openings(&receipts) {
                Ok(loaded) => {
                    texts.extend(receipts.iter().map(|receipt| receipt.sequence).zip(loaded));
                }
                // The instance itself was replaced, not only its transcript.
                Err(HostError::Revoked) => return Err(HostError::Revoked),
                Err(_) => {
                    unread = None;
                    picked.retain(|entry| entry.transcript().is_none());
                }
            }
        }
        let mut more = picked.len() > limit;
        picked.truncate(limit);

        let mut rows = Vec::with_capacity(picked.len());
        let mut last = None;
        let mut bytes = 0;
        for mut entry in picked {
            if !entry.row.protected {
                let text = match entry.content {
                    Content::Stored(body) => body.message.clone(),
                    Content::Opening(receipt) => {
                        texts.remove(&receipt.sequence).ok_or_else(invalid)?
                    }
                };
                bytes += text.len();
                if let Some(AssistantNoticeSource::Web { name, url }) = &entry.row.source {
                    bytes += name.len() + url.len();
                }
                if bytes > ASSISTANT_NOTICES_PAGE_TEXT_BYTES {
                    more = true;
                    break;
                }
                // Older rows can hold separators that the wire refuses.
                entry.row.text = Some(text.replace(['\u{2028}', '\u{2029}'], "\n"));
            }
            last = Some(entry.position);
            rows.push(entry.row);
        }
        Ok(Outcome::Page {
            rows,
            next: last.filter(|_| more).map(cursor),
            unread,
        })
    }
}

/// `found` holds the read state and whether the source is still authorized.
fn settle(
    found: Option<(&mut ReadState, bool)>,
    id: &str,
    revision: u64,
    reader: ContentDigest,
    now: Timestamp,
) -> Outcome {
    let id = id.to_owned();
    match found {
        None => Outcome::Conflict {
            id,
            current_revision: None,
        },
        Some((_, false)) => Outcome::Protected { id },
        Some(_) if revision != REVISION => Outcome::Conflict {
            id,
            current_revision: Some(REVISION),
        },
        Some((delivery, true)) => {
            let (first, replay) = delivery.mark_read(reader, now);
            Outcome::Acknowledged {
                id,
                revision,
                // A clock set back must not report a time in the future.
                acknowledged_at: first.min(now),
                replay,
            }
        }
    }
}

fn settle_stored(
    journal: &mut Reminders,
    writers: &Writers,
    id: &str,
    revision: u64,
    reader: ContentDigest,
    now: Timestamp,
) -> Outcome {
    let row = journal
        .events
        .iter_mut()
        .find(|row| row.id.as_str() == id)
        .and_then(|row| {
            let grant = row.body.as_ref()?.grant_revision;
            let allowed = authorized(writers, row.owner, grant);
            Some((&mut row.delivery, allowed))
        });
    settle(row, id, revision, reader, now)
}

fn settle_opening(
    outbox: &mut Outbox,
    found: Option<usize>,
    writers: &Writers,
    id: &str,
    revision: u64,
    reader: ContentDigest,
    now: Timestamp,
) -> Outcome {
    let row = found
        .and_then(|index| outbox.events.get_mut(index))
        .map(|row| {
            let grant = &row.authorization;
            let allowed = authorized(writers, grant.owner, grant.send_revision);
            (&mut row.delivery, allowed)
        });
    settle(row, id, revision, reader, now)
}

fn changed(result: &Outcome) -> bool {
    matches!(result, Outcome::Acknowledged { replay: false, .. })
}

struct Answer {
    result: Outcome,
    reminders: ContentDigest,
    /// None means that the contact journal had no part in this answer.
    outbox: Option<ContentDigest>,
}

/// One request at one instant with the writers authorized then.
struct Call<'a> {
    visit: &'a Visit<'a>,
    instance: &'a Path,
    writers: Writers,
    now: Timestamp,
    until: Timestamp,
    live: &'a dyn Fn() -> bool,
}

impl Call<'_> {
    fn page(
        &self,
        journal: &Reminders,
        after: Option<&str>,
        limit: u8,
        unread_only: bool,
    ) -> Result<Answer, HostError> {
        let record = self.visit.record;
        let directory = &self.visit.source.directory;
        // Reminders must not depend on a readable contact policy.
        let outbox = storage::read::<Outbox>(directory, &record.instance).ok();
        let result = Board::new(record, journal, outbox.as_ref(), &self.writers, self.now).page(
            after,
            limit,
            unread_only,
            |receipts| inbox::canonical_texts(self.instance, directory, record, receipts),
        )?;
        Ok(Answer {
            result,
            reminders: snapshot(journal)?,
            outbox: outbox.as_ref().map(snapshot).transpose()?,
        })
    }

    /// Read without a lock which journal holds the notice, then decide again
    /// under its lock and a second check of the release.
    fn acknowledge(
        &self,
        journal: &Reminders,
        sharing: NonZeroU64,
        id: &str,
        revision: u64,
    ) -> Result<Answer, HostError> {
        let record = self.visit.record;
        let directory = &self.visit.source.directory;
        let key = &record.instance;
        let reader = owner(record, self.visit.member)?;
        if journal.events.iter().any(|row| row.id.as_str() == id) {
            let mut store = Transaction::<Reminders>::begin(directory, key)?;
            enrollment(self.visit, &store.data, Some(sharing))?;
            let result = settle_stored(
                &mut store.data,
                &self.writers,
                id,
                revision,
                reader,
                self.now,
            );
            if changed(&result) {
                store.save_guarded(self.now, self.until, self.live)?;
            }
            return Ok(Answer {
                result,
                reminders: snapshot(&store.data)?,
                outbox: None,
            });
        }
        // An unreadable contact journal must not report the notice as gone.
        let outbox = storage::read::<Outbox>(directory, key)?;
        if find_opening(record, &outbox, id)?.is_none() {
            return Ok(Answer {
                result: settle(None, id, revision, reader, self.now),
                reminders: snapshot(journal)?,
                outbox: Some(snapshot(&outbox)?),
            });
        }
        // The same order as a calendar contact: Outbox before Reminders.
        let mut store = Transaction::<Outbox>::begin(directory, key)?;
        let held = Transaction::<Reminders>::begin(directory, key)?;
        enrollment(self.visit, &held.data, Some(sharing))?;
        let found = find_opening(record, &store.data, id)?;
        let result = settle_opening(
            &mut store.data,
            found,
            &self.writers,
            id,
            revision,
            reader,
            self.now,
        );
        if changed(&result) {
            store.save_guarded(self.now, self.until, self.live)?;
        }
        Ok(Answer {
            result,
            reminders: snapshot(&held.data)?,
            outbox: Some(snapshot(&store.data)?),
        })
    }
}

struct Witness {
    source: Source,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    reminders: ContentDigest,
    outbox: Option<ContentDigest>,
    writers: Writers,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // device rights. Keep the used journals locked through transmission.
        let revoked = |_: HostError| PortError::Revoked;
        let directory = &self.source.directory;
        let key = &self.source.instance.key;
        self.source.current().map_err(revoked)?;
        let _contacts = match self.outbox {
            Some(expected) => {
                let held = Transaction::<Outbox>::begin(directory, key).map_err(revoked)?;
                if snapshot(&held.data).map_err(revoked)? != expected {
                    return Err(PortError::Revoked);
                }
                Some(held)
            }
            None => None,
        };
        let notices = Transaction::<Reminders>::begin(directory, key).map_err(revoked)?;
        if snapshot(&notices.data).map_err(revoked)? != self.reminders
            || self.source.current().is_err()
            || !hosted_here(&self.source.home, &self.record)
            || require_delegate_owner(&self.source.remote, &self.member).is_err()
            || writers(&self.source, &self.record).map_err(revoked)? != self.writers
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::dod::{
        FeedCursor,
        incident::{FactRevisions, FindingOccurrence, IncidentGrouping},
    };
    use harw_protocol::uia::AssistantInstanceId;
    use harw_session_host::uia_catalog::PersonalUiaCatalog;
    use harw_types::NodeId;

    use super::super::tests::{approved, fixture, private_directory, timing};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(seconds: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(1_000_000 + seconds)?)
    }

    fn notice(id: &str, device: &str, created: i64) -> TestResult<inbox::Reminder> {
        Ok(inbox::Reminder {
            id: WorkId::try_from_str(id)?,
            owner: ContentDigest::of(device.as_bytes()),
            body: Some(Body {
                grant_revision: NonZeroU64::MIN,
                message: format!("text of {id}"),
                due: at(created)?,
                created_at: at(created)?,
                kind: Some(AssistantNoticeKind::Research),
                source: Some(AssistantNoticeSource::Schedule { id: "plan".into() }),
                expires_at: None,
            }),
            delivery: ReadState::default(),
            retry_until: None,
        })
    }

    fn journal(rows: Vec<inbox::Reminder>) -> Reminders {
        Reminders {
            events: rows,
            ..Reminders::default()
        }
    }

    fn both() -> Writers {
        ["phone", "desktop"]
            .map(|device| (ContentDigest::of(device.as_bytes()), NonZeroU64::MIN))
            .into()
    }

    struct Page {
        rows: Vec<AssistantNoticeRow>,
        next: Option<String>,
        unread: Option<u32>,
    }

    impl Page {
        fn ids(&self) -> Vec<&str> {
            self.rows.iter().map(|row| row.id.as_str()).collect()
        }
    }

    fn list(
        journal: &Reminders,
        writers: &Writers,
        after: Option<&str>,
        limit: u8,
        unread_only: bool,
    ) -> TestResult<Page> {
        let (record, _) = fixture()?;
        let empty = Outbox::default();
        let board = Board::new(&record, journal, Some(&empty), writers, at(1000)?);
        read(board.page(after, limit, unread_only, |_| Err(invalid()))?)
    }

    fn read(result: Outcome) -> TestResult<Page> {
        let Outcome::Page { rows, next, unread } = result else {
            return Err("no page".into());
        };
        Ok(Page { rows, next, unread })
    }

    #[test]
    fn notices_of_every_device_appear_together_newest_first() -> TestResult {
        let mut old = notice("old", "phone", 5)?;
        if let Some(body) = &mut old.body {
            body.kind = None;
            body.message = "one\u{2028}two".into();
        }
        let mut gone = notice("gone", "phone", 40)?;
        gone.body = None;
        let journal = journal(vec![
            notice("a", "phone", 10)?,
            notice("b", "desktop", 30)?,
            old,
            gone,
        ]);
        let page = list(&journal, &both(), None, 20, false)?;
        assert_eq!(page.ids(), ["b", "a", "old"]);
        assert_eq!((page.unread, page.next), (Some(3), None));
        assert!(page.rows[0].due_at.is_none());
        let old = &page.rows[2];
        assert!(old.kind == AssistantNoticeKind::Reminder && old.due_at == Some(at(5)?));
        assert_eq!(old.text.as_deref(), Some("one\ntwo"));
        Ok(())
    }

    #[test]
    fn a_withdrawn_or_replaced_grant_hides_the_content() -> TestResult {
        let journal = journal(vec![
            notice("a", "phone", 10)?,
            notice("b", "desktop", 20)?,
            notice("c", "lost", 30)?,
        ]);
        let mut writers = both();
        writers.insert(
            ContentDigest::of(b"desktop"),
            NonZeroU64::MIN.saturating_add(1),
        );
        let page = list(&journal, &writers, None, 20, false)?;
        assert_eq!(page.ids(), ["c", "b", "a"]);
        assert_eq!(page.unread, Some(1));
        for row in &page.rows[..2] {
            assert!(row.protected && row.text.is_none() && row.source.is_none());
        }
        assert!(!page.rows[2].protected && page.rows[2].source.is_some());
        let open = list(&journal, &writers, None, 20, true)?;
        assert_eq!(open.ids(), ["a"]);
        Ok(())
    }

    #[test]
    fn a_cursor_survives_new_and_retired_rows_and_equal_times() -> TestResult {
        let mut journal = journal(Vec::new());
        for id in ["a", "b", "c", "d", "e"] {
            journal.events.push(notice(id, "phone", 10)?);
        }
        let all = list(&journal, &both(), None, 20, false)?;
        let expected: Vec<_> = all.ids().into_iter().map(str::to_owned).collect();
        let first = list(&journal, &both(), None, 2, false)?;
        assert_eq!(first.ids(), expected[..2]);
        journal.events.push(notice("newer", "phone", 50)?);
        journal
            .events
            .retain(|row| row.id.as_str() != expected[1].as_str());
        let mut seen = Vec::new();
        let mut next = first.next;
        while let Some(after) = next {
            let page = list(&journal, &both(), Some(&after), 1, false)?;
            seen.extend(page.rows.into_iter().map(|row| row.id));
            next = page.next;
        }
        assert_eq!(seen, expected[2..]);
        for damaged in ["", "a", "1_", "1_ab", "x_0"] {
            assert!(position(damaged).is_err(), "{damaged}");
        }
        Ok(())
    }

    #[test]
    fn long_texts_shorten_a_page_without_losing_a_row() -> TestResult {
        let mut journal = journal(Vec::new());
        for index in 0..5 {
            let mut row = notice(&format!("n{index}"), "phone", index)?;
            if let Some(body) = &mut row.body {
                body.message = "a".repeat(4096);
            }
            journal.events.push(row);
        }
        let first = list(&journal, &both(), None, 20, false)?;
        assert_eq!(first.ids(), ["n4", "n3", "n2", "n1"]);
        let after = first.next.ok_or("no further page")?;
        let second = list(&journal, &both(), Some(&after), 20, false)?;
        assert_eq!(second.ids(), ["n0"]);
        assert!(second.next.is_none());
        Ok(())
    }

    #[test]
    fn an_unreadable_part_leaves_the_count_unknown() -> TestResult {
        let (record, _) = fixture()?;
        let rows = journal(vec![notice("a", "phone", 10)?]);
        let board = Board::new(&record, &rows, None, &both(), at(1000)?);
        let page = read(board.page(None, 20, false, |_| Err(invalid()))?)?;
        assert_eq!((page.ids(), page.unread), (vec!["a"], None));
        // A row from the future is left out after the clock was set back.
        let empty = Outbox::default();
        let board = Board::new(&record, &rows, Some(&empty), &both(), at(5)?);
        let page = read(board.page(None, 20, false, |_| Err(invalid()))?)?;
        assert!(page.rows.is_empty() && page.unread.is_none());
        Ok(())
    }

    /// Two published openings, recorded at 10 and 11 seconds.
    fn contacts(record: &PersonalUiaRecord) -> TestResult<Outbox> {
        let now = at(0)?;
        let mut outbox = Outbox::default();
        for (index, fact) in ["sketch", "garden"].into_iter().enumerate() {
            outbox.issue(approved(fact, now)?, timing(now)?, now)?;
            let occurrence = outbox.events[index].occurrence;
            outbox.events[index].state = State::Published {
                receipt: AssistantInteractionReceipt {
                    id: AssistantInteractionReceipt::event_id(record, occurrence)?,
                    sequence: 7 + index as u64,
                    recorded_at: at(10 + index as i64)?,
                    text_digest: ContentDigest::of(fact.as_bytes()),
                },
            };
        }
        Ok(outbox)
    }

    #[test]
    fn an_unreadable_transcript_never_hides_reminders() -> TestResult {
        let (record, _) = fixture()?;
        let outbox = contacts(&record)?;
        let mut writers = both();
        writers.insert(outbox.events[0].authorization.owner, NonZeroU64::MIN);
        // Both openings are newer than "b" and "a" and would fill a page.
        let rows = journal(vec![
            notice("a", "phone", 1)?,
            notice("b", "phone", 2)?,
            notice("newest", "phone", 50)?,
        ]);
        for unread_only in [false, true] {
            let mut seen = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let board = Board::new(&record, &rows, Some(&outbox), &writers, at(1000)?);
                let result = board.page(after.as_deref(), 2, unread_only, |_| Err(invalid()))?;
                let page = read(result)?;
                if after.is_none() {
                    assert_eq!(page.unread, None);
                }
                // The wire refuses a further page after an empty one.
                assert!(page.next.is_none() || !page.rows.is_empty());
                assert!(page.rows.iter().all(|row| !row.protected));
                seen.extend(page.rows.into_iter().map(|row| row.id));
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(seen, ["newest", "b", "a"]);
        }
        let board = Board::new(&record, &rows, Some(&outbox), &writers, at(1000)?);
        let replaced = board.page(None, 2, false, |_| Err(HostError::Revoked));
        assert!(matches!(replaced, Err(HostError::Revoked)));
        Ok(())
    }

    #[test]
    fn openings_keep_their_own_text_and_grant() -> TestResult {
        let (record, _) = fixture()?;
        let mut outbox = contacts(&record)?;
        let rows = Reminders::default();
        let owner = outbox.events[0].authorization.owner;
        let writers = Writers::from([(owner, NonZeroU64::MIN)]);
        let texts = |receipts: &[&AssistantInteractionReceipt]| -> Result<Vec<String>, HostError> {
            assert!(receipts.is_sorted_by_key(|receipt| receipt.sequence));
            Ok(receipts
                .iter()
                .map(|receipt| format!("opening {}", receipt.sequence))
                .collect())
        };
        let board = Board::new(&record, &rows, Some(&outbox), &writers, at(1000)?);
        let page = read(board.page(None, 20, false, texts)?)?;
        let shown: Vec<_> = page.rows.iter().map(|row| row.text.as_deref()).collect();
        assert_eq!(shown, [Some("opening 8"), Some("opening 7")]);
        // Without the grant the transcript is not even read.
        let board = Board::new(&record, &rows, Some(&outbox), &Writers::new(), at(1000)?);
        let page = read(board.page(None, 20, false, |_| Err(HostError::Revoked))?)?;
        assert!(page.rows.iter().all(|row| row.protected));
        assert_eq!((page.rows.len(), page.unread), (2, Some(0)));

        let id = page.rows[0].id.clone();
        let reader = ContentDigest::of(b"tablet");
        let found = find_opening(&record, &outbox, &id)?;
        let revision = outbox.revision;
        for (writers, done) in [(&Writers::new(), false), (&writers, true)] {
            let result = settle_opening(
                &mut outbox,
                found,
                writers,
                &id,
                REVISION,
                reader,
                at(1000)?,
            );
            assert_eq!(changed(&result), done);
        }
        assert_eq!(outbox.revision, revision);

        // A receipt of another occurrence is neither shown nor acknowledged.
        outbox.events[1].occurrence = ContentDigest::of(b"other");
        assert!(find_opening(&record, &outbox, &id).is_err());
        let board = Board::new(&record, &rows, Some(&outbox), &writers, at(1000)?);
        let page = read(board.page(None, 20, false, texts)?)?;
        assert_eq!((page.rows.len(), page.unread), (1, None));
        Ok(())
    }

    #[test]
    fn acknowledging_keeps_the_first_time_for_all_devices() -> TestResult {
        let mut gone = notice("gone", "phone", 10)?;
        gone.body = None;
        let mut journal = journal(vec![
            notice("a", "phone", 10)?,
            notice("lost", "lost", 10)?,
            gone,
        ]);
        let reader = ContentDigest::of(b"tablet");
        let mut settle = |id: &str, revision, now| {
            settle_stored(&mut journal, &both(), id, revision, reader, now)
        };
        for id in ["gone", "unknown"] {
            assert!(matches!(
                settle(id, REVISION, at(100)?),
                Outcome::Conflict {
                    current_revision: None,
                    ..
                }
            ));
        }
        assert!(matches!(
            settle("lost", REVISION, at(100)?),
            Outcome::Protected { .. }
        ));
        assert!(matches!(
            settle("a", 2, at(100)?),
            Outcome::Conflict {
                current_revision: Some(REVISION),
                ..
            }
        ));
        for (now, again) in [(at(100)?, false), (at(200)?, true)] {
            let result = settle("a", REVISION, now);
            assert_eq!(changed(&result), !again);
            let Outcome::Acknowledged {
                acknowledged_at,
                replay,
                ..
            } = result
            else {
                return Err("not acknowledged".into());
            };
            assert_eq!((acknowledged_at, replay), (at(100)?, again));
        }
        let page = list(&journal, &both(), None, 20, false)?;
        let row = page.rows.iter().find(|row| row.id == "a").ok_or("no row")?;
        assert_eq!(row.acknowledged_at, Some(at(100)?));
        assert_eq!(page.unread, Some(0));
        Ok(())
    }

    #[test]
    fn every_kind_is_stored_once_with_its_source_and_expiry() -> TestResult {
        let (_folder, dir) = private_directory()?;
        let (record, member) = fixture()?;
        let now = Timestamp::now();
        let writer = Writer {
            dir: &dir,
            record: &record,
            member: &member,
            grant_revision: NonZeroU64::MIN,
            due: None,
            created_at: now,
            retry_until: Timestamp::MAX,
        };
        let key = WorkId::try_from_str("watch-01")?;
        let source = AssistantNoticeSource::Watch { id: "disk".into() };
        let later = now.checked_add(SignedDuration::from_hours(1))?;
        for _ in 0..2 {
            enqueue(
                &writer,
                AssistantNoticeKind::Watch,
                &key,
                Some(source.clone()),
                "The disk is full",
                Some(later),
            )?;
        }
        let stored = storage::read::<Reminders>(&dir, &record.instance)?;
        let [row] = stored.events.as_slice() else {
            return Err("not exactly one row".into());
        };
        let body = row.body.as_ref().ok_or("no body")?;
        assert!(body.kind == Some(AssistantNoticeKind::Watch) && body.source == Some(source));
        assert_eq!((body.due, body.expires_at), (now, Some(later)));
        Ok(())
    }

    fn incident(id: &str, absorbed: &[&str]) -> TestResult<IncidentRecord> {
        let uuid = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
        let record = IncidentRecord {
            version: 1,
            id: ContentDigest::of(id.as_bytes()),
            owner: ContentDigest::of(b"owner"),
            node: NodeId::try_from_str("server")?,
            epoch: uuid.into(),
            grouping: IncidentGrouping::Unknown,
            revision: 1,
            facts: FactRevisions::FIRST,
            opened_unix: 100,
            updated_unix: 100,
            occurrences: vec![FindingOccurrence {
                finding_id: uuid.into(),
                position: FeedCursor {
                    instance: uuid.into(),
                    sequence: 1,
                },
                record_digest: ContentDigest::of(b"record"),
                rule: "exec".into(),
                severity: ImpactSeverity::Medium,
                basis: None,
                observed_unix: 100,
                boot: None,
                target: None,
                process: None,
            }],
            omitted_occurrences: 0,
            containment: None,
            evidence: Vec::new(),
            counterevidence: Vec::new(),
            hypotheses: Vec::new(),
            candidates: Vec::new(),
            assessments: Vec::new(),
            reviews: Vec::new(),
            receipts: Vec::new(),
            omitted_receipts: 0,
            recovery: None,
            containment_plan: None,
            absorbed: absorbed
                .iter()
                .map(|id| ContentDigest::of(id.as_bytes()))
                .collect(),
        };
        assert!(record.valid());
        Ok(record)
    }

    #[test]
    fn a_duty_keeps_its_start_until_it_is_withdrawn() -> TestResult {
        let [first, second] = [b"first", b"other"].map(|id| ContentDigest::of(id));
        let mut notices = SecurityNotices::default();
        assert!(!notices.align(&[], at(0)?));
        assert!(notices.align(&[first], at(10)?));
        assert!(!notices.align(&[first], at(20)?));
        assert!(notices.align(&[first, second], at(30)?));
        assert_eq!(notices.since(first), Some(at(10)?.as_second()));
        assert_eq!(notices.since(second), Some(at(30)?.as_second()));
        assert!(notices.align(&[second], at(40)?));
        assert_eq!(notices.since(first), None);
        // The time without the duty never becomes news.
        assert!(notices.align(&[first, second], at(50)?));
        assert_eq!(notices.since(first), Some(at(50)?.as_second()));

        let many: Vec<_> = (0..MAX_NOTIFYING + 1)
            .map(|index| ContentDigest::of(index.to_string().as_bytes()))
            .collect();
        assert!(notices.align(&many, at(60)?));
        assert!(notices.valid() && notices.since(many[MAX_NOTIFYING]).is_none());
        assert!(!notices.align(&many, at(70)?));
        Ok(())
    }

    #[test]
    fn only_a_later_occurrence_of_a_reported_incident_is_news() -> TestResult {
        let mut notices = SecurityNotices::default();
        let first = incident("first", &[])?;
        assert!(!notices.known(&first) && !notices.settled(&first, (100, 5)));
        notices.enter(&first, (100, 5));
        assert!(notices.known(&first));
        for (at, settled) in [
            ((100, 5), true),
            ((100, 4), true),
            ((99, 9), true),
            ((100, 6), false),
            ((101, 1), false),
        ] {
            assert_eq!(notices.settled(&first, at), settled, "{at:?}");
        }
        assert!(!notices.known(&incident("second", &[])?));

        // A joined record keeps what was reported under its former id.
        let joined = incident("joined", &["first"])?;
        assert!(notices.known(&joined) && notices.settled(&joined, (100, 5)));
        assert!(!notices.settled(&joined, (101, 1)));
        let before = notices.enter(&joined, (101, 1));
        assert!(notices.settled(&joined, (101, 1)));
        assert_eq!(notices.reported.len(), 1);
        notices.restore(before);
        assert!(notices.settled(&first, (100, 5)) && !notices.settled(&joined, (101, 1)));

        for index in 0..MAX_REPORTED {
            notices.enter(&incident(&format!("i{index}"), &[])?, (200, 1));
        }
        assert!(notices.valid() && notices.reported.len() == MAX_REPORTED);
        // The oldest entry made room.
        assert!(!notices.known(&first));
        assert!(notices.known(&incident("i0", &[])?));
        Ok(())
    }

    #[test]
    fn a_reserved_occurrence_survives_a_restart() -> TestResult {
        let (folder, dir) = private_directory()?;
        let (record, _) = fixture()?;
        let key = &record.instance;
        let duty = ContentDigest::of(b"duty");
        let first = incident("first", &[])?;
        let mut store = Transaction::<SecurityNotices>::begin(&dir, key)?;
        store.data.align(&[duty], at(0)?);
        store.data.enter(&first, (100, 5));
        store.save()?;
        drop(store);
        let reopened = crate::personal_uia_provision::open_private(folder.path())?;
        let stored = storage::read::<SecurityNotices>(&reopened, key)?;
        assert_eq!(stored.since(duty), Some(at(0)?.as_second()));
        assert!(stored.settled(&first, (100, 5)) && !stored.settled(&first, (100, 6)));
        Ok(())
    }

    #[test]
    fn one_occurrence_keeps_one_message_id() -> TestResult {
        let (record, _) = fixture()?;
        let id = |record: &PersonalUiaRecord, name: &str, at, severity, changed| -> TestResult<_> {
            let incident = incident(name, &[])?;
            let language = UiLanguage::German;
            Ok(SecurityNotice::of(record, &incident, severity, at, changed, language)?.id)
        };
        let medium = ImpactSeverity::Medium;
        let first = id(&record, "first", (100, 5), medium, false)?;
        assert_eq!(
            first,
            id(&record, "first", (100, 5), ImpactSeverity::High, true)?
        );
        let mut foreign = record.clone();
        foreign.instance.instance_id = AssistantInstanceId::parse("second")?;
        for other in [
            id(&record, "first", (100, 6), medium, false)?,
            id(&record, "first", (101, 5), medium, false)?,
            id(&record, "second", (100, 5), medium, false)?,
            id(&foreign, "first", (100, 5), medium, false)?,
        ] {
            assert_ne!(first, other);
        }
        Ok(())
    }

    #[test]
    fn a_security_message_is_stored_once_and_links_to_its_incident() -> TestResult {
        let (_folder, dir) = private_directory()?;
        let (_state, state) = private_directory()?;
        let (record, member) = fixture()?;
        let catalog = PersonalUiaCatalog::from_directory(state)?;
        let writer = SecurityWriter {
            dir: &dir,
            catalog: &catalog,
            record: &record,
            epoch: NonZeroU64::MIN,
            grant: PersonalUiaGrantState {
                node: member.node.clone(),
                key_fingerprint: member.key_fingerprint,
                membership_revision: member.issued_revision,
                revision: NonZeroU64::MIN,
                expires_at: UNTIL_REVOKED,
                capabilities: Vec::new(),
                revoked: false,
            },
        };
        let incident = incident("first", &[])?;
        let notice = SecurityNotice::of(
            &record,
            &incident,
            ImpactSeverity::Medium,
            (100, 5),
            false,
            UiLanguage::English,
        )?;
        assert!(!reported(&dir, &record.instance, &notice.id)?);
        notice.publish(&writer, &member)?;
        assert!(reported(&dir, &record.instance, &notice.id)?);
        let stored = storage::read::<Reminders>(&dir, &record.instance)?;
        let [row] = stored.events.as_slice() else {
            return Err("not exactly one row".into());
        };
        let body = row.body.as_ref().ok_or("no body")?;
        let source = AssistantNoticeSource::Incident {
            id: incident.id.to_string(),
        };
        assert!(source.valid() && body.source == Some(source));
        assert!(body.kind == Some(AssistantNoticeKind::Security));
        assert!(body.expires_at.is_none() && body.due == body.created_at);
        assert!(body.message.contains("Severity: Medium."));
        Ok(())
    }

    #[test]
    fn a_security_text_names_only_the_severity() -> TestResult {
        let (record, _) = fixture()?;
        let incident = incident("first", &[])?;
        for language in [
            UiLanguage::English,
            UiLanguage::German,
            UiLanguage::Spanish,
            UiLanguage::French,
        ] {
            for severity in [
                ImpactSeverity::Info,
                ImpactSeverity::Low,
                ImpactSeverity::Medium,
                ImpactSeverity::High,
                ImpactSeverity::Critical,
            ] {
                let text = |changed| {
                    SecurityNotice::of(&record, &incident, severity, (100, 5), changed, language)
                        .map(|notice| notice.text)
                };
                let (new, changed) = (text(false)?, text(true)?);
                assert_ne!(new, changed);
                for text in [new, changed] {
                    assert!(!text.trim().is_empty() && !text.contains('{'));
                    assert!(!text.contains(&incident.id.to_string()) && !text.contains("exec"));
                }
            }
        }
        Ok(())
    }
}
