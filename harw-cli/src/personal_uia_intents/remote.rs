//! The proposals for owner devices. Reading needs the device grant. A decision
//! also needs its right to send messages, and a confirmation the right of the
//! target feature on top. The host calls this under the shared catalog lock,
//! so nothing here may take the exclusive one.
//!
//! A confirmation has one attempt. It is stored as started before the target
//! feature is called and with its result after that. Whatever happens between
//! the two leaves an unknown outcome, which is shown and never tried again.

#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    num::NonZeroU64,
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_INTENTS_PAGE, ASSISTANT_REVIEW_SECS, AssistantCapability, AssistantInstanceKey,
        AssistantInstanceRef, AssistantIntentBlock as Block, AssistantIntentBody as Body,
        AssistantIntentDecision as Decision, AssistantIntentQuestion as Question,
        AssistantIntentReceipt, AssistantIntentRow, AssistantIntentTarget,
        AssistantIntentTargetKind, AssistantIntentWish as Wish, AssistantIntentsAction as Action,
        AssistantIntentsReply as Reply, AssistantIntentsRequest as Request,
        AssistantIntentsResult as Outcome, AssistantLearningControlAction, AssistantThreadId,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority as _, AssistantIntentsProvider,
    AssistantNotebookWitness, HostError, PersistentUiaReviewTargets, SessionHost,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use harw_types::{ContentDigest, ItemId};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use super::{
    label,
    storage::{self, Effect, Journal, Mark, NoteStep, Phase, Row, Writer},
    targets::{self, Done, Plan, Ports, Probe, Reach, Stop},
    unavailable,
};
use crate::{
    personal_uia_grant::{require_delegate_owner, require_permanent_owner},
    personal_uia_persona::learning,
    personal_uia_workbench::setup::{Source, identity},
};

/// The carrier also needs room for its own envelope.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;
/// The rows of one page. The rest is for the head of the reply.
const MAX_PAGE_BYTES: usize = MAX_REPLY_BYTES - 4096;
/// The result of an effect is worth more than one wait for the lock.
const RESULT_TRIES: u32 = 10;

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

/// One mounted instance.
#[derive(Clone)]
pub(crate) struct Served {
    pub(crate) source: Source,
    pub(crate) grants: Arc<PersonalUiaGrantStore>,
}

/// The proposals whose effect runs in this process. A started one that is not
/// here was left behind.
type Running = Mutex<HashSet<String>>;

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Served>,
    catalog: Arc<PersonalUiaCatalog>,
    targets: PersistentUiaReviewTargets,
    running: Running,
    /// Only for reviews. A restart ends every open review.
    key: Zeroizing<[u8; 32]>,
}

pub(crate) fn install(
    host: &SessionHost,
    catalog: Arc<PersonalUiaCatalog>,
    served: impl IntoIterator<Item = Served>,
) -> Result<(), HostError> {
    let mut instances = HashMap::new();
    for entry in served {
        if instances
            .insert(entry.source.instance.clone(), entry)
            .is_some()
        {
            return Err(HostError::Revoked);
        }
    }
    let mut key = Zeroizing::new([0; 32]);
    getrandom::fill(&mut key[..]).map_err(|_| HostError::Revoked)?;
    host.install_persistent_uia_intents(Arc::new(Fleet {
        instances,
        catalog,
        targets: host.persistent_uia_review_targets(),
        running: Mutex::default(),
        key,
    }))
}

impl AssistantIntentsProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let served = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let visit = Visit {
            served: served.clone(),
            record: record.clone(),
            member: admission.member().clone(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        let reach = Reach {
            targets: &self.targets,
            source: &served.source,
            catalog: &self.catalog,
            admission,
            record,
            attached,
        };
        visit.execute(&reach, &self.running, &self.key, request, attached)
    }
}

/// One device with its exact grant on one mounted instance.
struct Visit {
    served: Served,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.served.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, &self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, &self.member)
            .and_then(|()| require_permanent_owner(&source.remote, &self.member, self.expires_at))
            .map_err(|_| HostError::Revoked)
    }

    /// Whoever may send the message may also decide about its proposal.
    fn writable(&self) -> bool {
        let instance = &self.served.source.instance;
        let Ok(Some(grant)) = self.served.grants.current_grant(instance, &self.member) else {
            return false;
        };
        grant.revision == self.revision
            && grant.expires_at == self.expires_at
            && grant
                .capabilities
                .contains(&AssistantCapability::SendMessage)
    }

    fn binding(&self) -> Result<ContentDigest, HostError> {
        let source = &self.served.source;
        let (record, member) = (&self.record, &self.member);
        digest(&(
            "harw.personal-uia.intents.device/v1",
            (
                &source.profile,
                source.identity,
                identity(&source.directory)?,
            ),
            (
                &source.instance,
                &record.canonical_session,
                &record.definition,
                record.config_revision,
            ),
            (
                &member.tenant,
                &member.user_id,
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
            ),
            (self.revision, self.expires_at),
        ))
    }

    fn execute(
        self,
        ports: &dyn Ports,
        running: &Running,
        key: &[u8; 32],
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        let source = &self.served.source;
        if !attached()
            || request.instance != source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let started = Instant::now();
        let now = Timestamp::now();
        let until = now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let writable = self.writable();
        let desk = Desk {
            directory: &source.directory,
            instance: &self.record.instance,
            ports,
            running,
            device: device(&self.member)?,
            binding: self.binding()?,
            writable,
            key,
            now,
            until,
        };
        // Checked under the lock of the proposals, so it must not ask the grant
        // store. The enclosing host guard holds the grant through this call.
        let live = || attached() && self.current().is_ok() && fresh(started, now, until);
        let (result, seen) = desk.run(&request.action, &live)?;
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            revision: seen.revision,
            checked_at: now,
            expires_at: until,
            writable,
            result,
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&reply).map_err(|_| HostError::Revoked)?);
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(HostError::Revoked);
        }
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if !attached() || self.current().is_err() || !fresh(started, now, until) {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            visit: self,
            seen,
            writable,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

/// The device across its grants, so that a renewed grant still finds the
/// outcome of an earlier request.
fn device(member: &VerifiedUserMembership) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.intents.requester/v1",
        &member.tenant,
        &member.user_id,
        &member.device,
        &member.node,
        member.key_fingerprint,
    ))
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

/// The stored rows behind one answer, after a commit and never before it.
struct Seen {
    revision: u64,
    rows: Vec<Row>,
}

impl Seen {
    fn of(journal: &Journal, rows: impl IntoIterator<Item = Row>) -> Self {
        Self {
            revision: journal.revision,
            rows: rows.into_iter().collect(),
        }
    }

    /// What the tool notes meanwhile changes nothing here.
    fn holds(&self, journal: &Journal) -> bool {
        journal.revision == self.revision
            && self
                .rows
                .iter()
                .all(|row| journal.row(&row.id) == Some(row))
    }
}

struct Witness {
    visit: Visit,
    seen: Seen,
    writable: bool,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    fn holds(&self) -> Result<bool, HostError> {
        let visit = &self.visit;
        visit.current()?;
        let mut journal = storage::read(&visit.served.source.directory, &visit.record.instance)?;
        journal.tidy(self.checked);
        Ok(visit.writable() == self.writable
            && self.seen.holds(&journal)
            && fresh(self.started, self.checked, self.until))
    }
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard keeps the device policy, membership and
        // grant store shared through the transmission.
        if !self.holds().map_err(|_| PortError::Revoked)? {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

/// One request. Its caller has checked the device and its grant, and
/// `writable` tells whether the grant may send messages.
struct Desk<'a> {
    directory: &'a File,
    instance: &'a AssistantInstanceKey,
    ports: &'a dyn Ports,
    running: &'a Running,
    device: ContentDigest,
    binding: ContentDigest,
    writable: bool,
    key: &'a [u8; 32],
    now: Timestamp,
    until: Timestamp,
}

struct Listing<'a> {
    /// None selects only the canonical conversation.
    thread: Option<&'a AssistantThreadId>,
    closed: bool,
    /// Also what an older client cannot read.
    later: bool,
    offset: usize,
}

struct Apply<'a> {
    id: &'a str,
    expected: u64,
    decision: Decision,
    review: &'a str,
    review_until: Timestamp,
    request_id: &'a str,
}

/// Keeps a proposal among the running ones, also if its effect panics.
struct Attempt<'a> {
    running: &'a Running,
    id: String,
}

impl<'a> Attempt<'a> {
    fn begin(running: &'a Running, id: &str) -> Self {
        running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned());
        Self {
            running,
            id: id.to_owned(),
        }
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// What a confirmation carries out.
enum Planned {
    /// A change as its target feature reviewed it.
    Target(Box<Plan>),
    /// One message stays out of learning. The host does this itself, and what
    /// was already learned from the message stays.
    KeepOut {
        substance: ContentDigest,
        message: ItemId,
    },
}

impl Planned {
    fn substance(&self) -> ContentDigest {
        match self {
            Self::Target(plan) => plan.substance,
            Self::KeepOut { substance, .. } => *substance,
        }
    }

    /// None if nothing but the proposal limits the review.
    fn until(&self) -> Option<Timestamp> {
        match self {
            Self::Target(plan) => plan.until,
            Self::KeepOut { .. } => None,
        }
    }
}

/// Whether the proposal excludes one message. No target feature has a path
/// for it.
fn keeps_out(body: &Body) -> bool {
    matches!(
        body,
        Body::LearningWish {
            wish: Wish::DoNotGeneralize {}
        }
    )
}

/// The owner takes back what the reply proposed. Only a proposal that still
/// waits in the same conversation ends. A confirmed one, schedules and running
/// work stay as they are. `authorized` is checked directly before the write.
pub(crate) fn withdraw(
    directory: &File,
    key: &AssistantInstanceKey,
    thread: Option<&AssistantThreadId>,
    reply: &ItemId,
    authorized: impl FnOnce() -> bool,
) -> Result<(), HostError> {
    let open = |journal: &Journal| -> Vec<Row> {
        journal
            .rows
            .iter()
            .filter(|row| {
                row.phase.waits()
                    && row.head.as_ref() == Some(reply)
                    && row.thread.as_ref() == thread
            })
            .cloned()
            .collect()
    };
    if open(&storage::read(directory, key)?).is_empty() {
        return Ok(());
    }
    let writer = Writer::begin(directory, key)?;
    let mut journal = writer.read()?;
    journal.tidy(Timestamp::now());
    let rows = open(&journal);
    if rows.is_empty() {
        return Ok(());
    }
    for row in rows {
        journal.put(Row {
            phase: Phase::Retracted,
            question: None,
            candidates: Vec::new(),
            ..row
        })?;
    }
    writer.save(&journal, authorized)
}

/// A finished answer, or the row that a decision is about.
type Subject = Result<Row, Outcome>;

impl Desk<'_> {
    fn run(&self, action: &Action, live: &dyn Fn() -> bool) -> Result<(Outcome, Seen), HostError> {
        match action {
            Action::List {
                thread,
                include_closed,
                offset,
                expected,
            }
            | Action::ListAll {
                thread,
                include_closed,
                offset,
                expected,
            } => {
                let journal = self.journal()?;
                if expected.is_some_and(|expected| expected != journal.revision) {
                    return Ok((Outcome::Conflict {}, Seen::of(&journal, [])));
                }
                let listing = Listing {
                    thread: thread.as_ref(),
                    closed: *include_closed,
                    later: matches!(action, Action::ListAll { .. }),
                    offset: usize::from(*offset),
                };
                self.list(&journal, &listing)
            }
            Action::Status { request_id } => self.status(request_id, live),
            Action::Preview { .. } | Action::Apply { .. } if !self.writable => {
                Ok((Outcome::Protected {}, Seen::of(&self.journal()?, [])))
            }
            Action::Preview {
                id,
                expected,
                decision,
            } => self.preview(id, *expected, *decision, live),
            Action::Apply {
                id,
                expected,
                decision,
                review,
                review_until,
                request_id,
            } => self.apply(
                &Apply {
                    id,
                    expected: *expected,
                    decision: *decision,
                    review,
                    review_until: *review_until,
                    request_id,
                },
                live,
            ),
        }
    }

    /// The stored state without what has ended. It takes no lock.
    fn journal(&self) -> Result<Journal, HostError> {
        let mut journal = storage::read(self.directory, self.instance)?;
        journal.tidy(self.now);
        Ok(journal)
    }

    fn runs(&self, row: &Row) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&row.id)
    }

    /// None for a row that the tool only noted.
    fn shown(&self, row: &Row, block: Option<Block>) -> Option<AssistantIntentRow> {
        if row.phase == Phase::Started && !self.runs(row) {
            // Its process ended before the result was stored.
            let left = Row {
                phase: Phase::Uncertain,
                ..row.clone()
            };
            return left.shown(self.now, block);
        }
        row.shown(self.now, block)
    }

    fn answer(&self, row: &Row) -> Result<Box<AssistantIntentRow>, HostError> {
        self.shown(row, None).map(Box::new).ok_or_else(unavailable)
    }

    /// The proposals of exactly one conversation, newest first. A long page
    /// ends early instead of failing.
    fn list(&self, journal: &Journal, listing: &Listing<'_>) -> Result<(Outcome, Seen), HostError> {
        let offset = listing.offset;
        let listed: Vec<&Row> = journal
            .rows
            .iter()
            .rev()
            .filter(|row| row.thread.as_ref() == listing.thread)
            .filter(|row| row.phase != Phase::Staged && (listing.closed || !row.phase.settled()))
            // Left out before the offset, so that no page skips another row.
            .filter(|row| {
                listing.later
                    || self
                        .shown(row, None)
                        .is_some_and(|shown| shown.in_first_view())
            })
            .collect();
        // Asked once for the whole page.
        let mut excluding = None;
        let mut probe = Probe::new(self.ports);
        let mut rows = Vec::new();
        let mut seen = Vec::new();
        let mut room = MAX_PAGE_BYTES;
        for row in listed.iter().skip(offset).take(ASSISTANT_INTENTS_PAGE) {
            let block = if !row.phase.waits() {
                None
            } else if !keeps_out(&row.body) {
                probe.block(row)
            } else if row.about.is_none() {
                Some(Block::NotSupported)
            } else {
                *excluding.get_or_insert_with(|| match self.learning_right() {
                    Err(Stop::Refused(block)) => Some(block),
                    // An unknown answer blocks nothing here.
                    Ok(_) | Err(_) => None,
                })
            };
            let shown = self.shown(row, block).ok_or_else(unavailable)?;
            let size = serde_json::to_vec(&shown)
                .map_err(|_| HostError::Revoked)?
                .len()
                + 1;
            if size > room {
                break;
            }
            room -= size;
            rows.push(shown);
            seen.push((*row).clone());
        }
        let end = offset + rows.len();
        let next_offset = if !rows.is_empty() && end < listed.len() {
            Some(u16::try_from(end).map_err(|_| HostError::Revoked)?)
        } else {
            None
        };
        Ok((
            Outcome::Proposals { rows, next_offset },
            Seen::of(journal, seen),
        ))
    }

    fn request(&self, request_id: &str) -> Result<ContentDigest, HostError> {
        digest(&(
            "harw.personal-uia.intents.request/v1",
            self.instance,
            self.device,
            request_id,
        ))
    }

    /// Never acts. Only the receipt of background work can settle an unknown
    /// outcome later.
    fn status(
        &self,
        request_id: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Seen), HostError> {
        let journal = self.journal()?;
        let found = journal
            .committed(self.request(request_id)?)
            .and_then(|mark| journal.row(&mark.row))
            .cloned();
        let Some(row) = found else {
            return Ok((Outcome::Outcome { row: None }, Seen::of(&journal, [])));
        };
        if self.writable
            && row.phase.unsettled()
            && !self.runs(&row)
            && targets::has_receipt(&row.body)
            && let Some(done) = targets::receipt_of(self.ports, self.instance, &row)
        {
            let writer = Writer::begin(self.directory, self.instance)?;
            let mut journal = writer.read()?;
            journal.tidy(self.now);
            if journal.row(&row.id) != Some(&row) {
                return Err(HostError::Busy("Personal UIA proposal changed".into()));
            }
            let row = finished(&mut journal, row, done)?;
            writer.save(&journal, live)?;
            let outcome = Outcome::Outcome {
                row: Some(self.answer(&row)?),
            };
            return Ok((outcome, Seen::of(&journal, [row])));
        }
        let outcome = Outcome::Outcome {
            row: Some(self.answer(&row)?),
        };
        Ok((outcome, Seen::of(&journal, [row])))
    }

    /// The row at the expected revision, if it accepts the decision now.
    fn subject(&self, journal: &Journal, id: &str, expected: u64, decision: Decision) -> Subject {
        let row = journal
            .row(id)
            .filter(|row| row.phase != Phase::Staged && row.revision == expected)
            .ok_or(Outcome::Conflict {})?;
        let accepts = match decision {
            Decision::Confirm => row.phase == Phase::Pending,
            Decision::Dismiss | Decision::Retract => row.phase.waits(),
        };
        if !accepts {
            return Err(Outcome::Conflict {});
        }
        if self.now >= row.expires_at {
            return Err(Outcome::Refused {
                reason: Block::Expired,
            });
        }
        Ok(row.clone())
    }

    fn preview(
        &self,
        id: &str,
        expected: u64,
        decision: Decision,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Seen), HostError> {
        // An expired row would already be missing after the tidying.
        let stored = storage::read(self.directory, self.instance)?;
        let row = match self.subject(&stored, id, expected, decision) {
            Ok(row) => row,
            Err(outcome) => return Ok((outcome, Seen::of(&self.journal()?, []))),
        };
        let plan = match decision {
            Decision::Confirm => match self.plan(&row, live)? {
                Ok(plan) => Some(plan),
                Err(outcome) => return Ok((outcome, Seen::of(&self.journal()?, []))),
            },
            Decision::Dismiss | Decision::Retract => None,
        };
        let review_until = plan
            .as_ref()
            .and_then(Planned::until)
            .into_iter()
            .chain([row.expires_at])
            .fold(self.until, Timestamp::min);
        if review_until <= self.now {
            return Err(HostError::Revoked);
        }
        let review = self.review(&row, decision, plan.as_ref(), review_until)?;
        let outcome = Outcome::Review {
            review,
            review_until,
            row: self.answer(&row)?,
        };
        Ok((outcome, Seen::of(&self.journal()?, [row])))
    }

    /// The state of learning, if this device may change it.
    fn learning_right(&self) -> Result<u64, Stop> {
        let action = AssistantLearningControlAction::Status { thread: None };
        let shown = self.ports.learning(action)?;
        if !shown.writable {
            return Err(Stop::Refused(Block::NotEnrolled));
        }
        Ok(shown.generation)
    }

    /// The exclusion of the one message that the proposal refers to.
    fn keep_out(&self, row: &Row) -> Result<Planned, Stop> {
        let Some(message) = &row.about else {
            return Err(Stop::Refused(Block::NotSupported));
        };
        let generation = self.learning_right()?;
        let substance = digest(&(
            "harw.personal-uia.intent.keep-out/v1",
            self.instance,
            &row.thread,
            message,
            generation,
        ))
        .map_err(Stop::Host)?;
        Ok(Planned::KeepOut {
            substance,
            message: message.clone(),
        })
    }

    /// The preview of the target feature, or the answer if there is none.
    fn plan(
        &self,
        row: &Row,
        live: &dyn Fn() -> bool,
    ) -> Result<Result<Planned, Outcome>, HostError> {
        let planned = if keeps_out(&row.body) {
            self.keep_out(row)
        } else {
            targets::preview(self.ports, row, self.now).map(|plan| Planned::Target(Box::new(plan)))
        };
        match planned {
            Ok(plan) => Ok(Ok(plan)),
            Err(Stop::Refused(reason)) => Ok(Err(Outcome::Refused { reason })),
            Err(Stop::Conflict) => Ok(Err(Outcome::Conflict {})),
            Err(Stop::Ask(question)) => {
                self.ask_again(row, question, live)?;
                Ok(Err(Outcome::Conflict {}))
            }
            Err(Stop::Host(error)) => Err(error),
        }
    }

    /// The time of a proposal passed while it waited. The owner has to name a
    /// new one, and nothing moves it by itself.
    fn ask_again(
        &self,
        row: &Row,
        question: Question,
        live: &dyn Fn() -> bool,
    ) -> Result<(), HostError> {
        let mut asked = row.clone();
        let (Body::Remind { due_at, .. }
        | Body::Reflect { due_at, .. }
        | Body::Briefing { due_at, .. }
        | Body::Survey { due_at, .. }) = &mut asked.body
        else {
            return Ok(());
        };
        *due_at = None;
        asked.phase = Phase::NeedsAnswer;
        asked.question = Some(question);
        let writer = Writer::begin(self.directory, self.instance)?;
        let mut journal = writer.read()?;
        if journal.row(&row.id) != Some(row) {
            return Ok(());
        }
        journal.put(asked)?;
        writer.save(&journal, live)
    }

    /// Only this process can create a review, and it covers the exact device
    /// grant, the proposal, the decision, what the target feature showed and
    /// the end of the review.
    fn review(
        &self,
        row: &Row,
        decision: Decision,
        plan: Option<&Planned>,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.intents.review/v1",
            self.binding,
            (&row.id, row.revision, &row.body),
            decision,
            plan.map(Planned::substance),
            until,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(blake3::keyed_hash(self.key, &bytes).to_hex().to_string())
    }

    fn apply(
        &self,
        request: &Apply<'_>,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Seen), HostError> {
        let mark = Mark {
            id: self.request(request.request_id)?,
            content: digest(&(
                request.id,
                request.expected,
                request.decision,
                request.review,
                request.review_until,
            ))?,
            row: request.id.to_owned(),
        };
        if let Some(outcome) = self.repeated(&self.journal()?, &mark)? {
            return Ok(outcome);
        }
        let stored = storage::read(self.directory, self.instance)?;
        let row = match self.subject(&stored, request.id, request.expected, request.decision) {
            Ok(row) => row,
            Err(outcome) => return Ok((outcome, Seen::of(&self.journal()?, []))),
        };
        let latest = self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?;
        if request.review_until <= self.now || request.review_until > latest {
            return Err(HostError::Revoked);
        }
        let same = |plan: Option<&Planned>| -> Result<bool, HostError> {
            let review = self.review(&row, request.decision, plan, request.review_until)?;
            Ok(bool::from(
                request.review.as_bytes().ct_eq(review.as_bytes()),
            ))
        };
        let authorized = || live() && Timestamp::now() < request.review_until;
        let phase = match request.decision {
            Decision::Confirm => {
                let plan = match self.plan(&row, live)? {
                    Ok(plan) => plan,
                    Err(outcome) => return Ok((outcome, Seen::of(&self.journal()?, []))),
                };
                // The target is no longer what the owner saw.
                if !same(Some(&plan))? {
                    return Ok((Outcome::Conflict {}, Seen::of(&self.journal()?, [])));
                }
                return self.confirm(row, plan, mark, &authorized);
            }
            Decision::Dismiss => Phase::Dismissed,
            Decision::Retract => Phase::Retracted,
        };
        if !same(None)? {
            return Err(HostError::Revoked);
        }
        let writer = Writer::begin(self.directory, self.instance)?;
        let mut journal = writer.read()?;
        journal.tidy(self.now);
        if let Some(outcome) = self.repeated(&journal, &mark)? {
            return Ok(outcome);
        }
        if journal.row(&row.id) != Some(&row) {
            return Ok((Outcome::Conflict {}, Seen::of(&journal, [])));
        }
        let closed = Row {
            phase,
            question: None,
            candidates: Vec::new(),
            ..row
        };
        let closed = replaced(&mut journal, closed)?;
        journal.mark(mark);
        writer.save(&journal, authorized)?;
        self.applied(&journal, closed, false)
    }

    /// One request ID names one decision for ever.
    fn repeated(
        &self,
        journal: &Journal,
        mark: &Mark,
    ) -> Result<Option<(Outcome, Seen)>, HostError> {
        let Some(known) = journal.committed(mark.id) else {
            return Ok(None);
        };
        if known.content != mark.content {
            return Err(HostError::Revoked);
        }
        let row = journal.row(&known.row).cloned().ok_or(HostError::Revoked)?;
        self.applied(journal, row, true).map(Some)
    }

    fn applied(
        &self,
        journal: &Journal,
        row: Row,
        replayed: bool,
    ) -> Result<(Outcome, Seen), HostError> {
        let outcome = Outcome::Applied {
            row: self.answer(&row)?,
            replayed,
        };
        Ok((outcome, Seen::of(journal, [row])))
    }

    /// The only place with an effect. It is stored as started first, and the
    /// lock is free while the target feature works.
    fn confirm(
        &self,
        row: Row,
        plan: Planned,
        mark: Mark,
        authorized: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Seen), HostError> {
        let (started, attempt) = {
            let writer = Writer::begin(self.directory, self.instance)?;
            let mut journal = writer.read()?;
            journal.tidy(self.now);
            if let Some(outcome) = self.repeated(&journal, &mark)? {
                return Ok(outcome);
            }
            if journal.row(&row.id) != Some(&row) {
                return Ok((Outcome::Conflict {}, Seen::of(&journal, [])));
            }
            let started = Row {
                phase: Phase::Started,
                effect: Some(Effect {
                    request_id: targets::request_id(&row),
                    started_at: Timestamp::now(),
                    note: None,
                }),
                ..row
            };
            let started = replaced(&mut journal, started)?;
            journal.mark(mark);
            // Only now, because another device may just carry out this one.
            let attempt = Attempt::begin(self.running, &started.id);
            writer.save(&journal, authorized)?;
            (started, attempt)
        };
        let (current, done) = match plan {
            Planned::Target(plan) => {
                let mut current = started.clone();
                let mut noted = |step: NoteStep| -> Result<(), HostError> {
                    current = self.store(&current, |journal, mut row| {
                        if let Some(effect) = &mut row.effect {
                            effect.note = Some(step);
                        }
                        replaced(journal, row)
                    })?;
                    Ok(())
                };
                let done = targets::apply(self.ports, self.instance, &started, *plan, &mut noted);
                (current, done)
            }
            Planned::KeepOut { message, .. } => {
                let done = self.exclude(&started, &message, authorized);
                (started, done)
            }
        };
        // If this fails, the outcome stays open and is never tried again.
        let row = self.store(&current, |journal, row| finished(journal, row, done))?;
        drop(attempt);
        let journal = self.journal()?;
        self.applied(&journal, row, false)
    }

    /// Excludes only this message. An error counts as failed only if it proves
    /// that nothing was written.
    fn exclude(&self, row: &Row, message: &ItemId, authorized: &dyn Fn() -> bool) -> Done {
        let excluded = learning::exclude_message(
            self.directory,
            self.instance,
            row.thread.as_ref(),
            message,
            authorized,
        );
        match excluded {
            Ok(receipt) => Done::Applied {
                target: message_target(message),
                receipt,
            },
            Err(
                HostError::Busy(_)
                | HostError::Revoked
                | HostError::Denied(_)
                | HostError::NotFound,
            ) => Done::Failed,
            Err(_) => Done::Uncertain,
        }
    }

    /// Records what already happened, so no right is asked again.
    fn store(
        &self,
        expected: &Row,
        change: impl FnOnce(&mut Journal, Row) -> Result<Row, HostError>,
    ) -> Result<Row, HostError> {
        let mut tries = 1;
        let writer = loop {
            match Writer::begin(self.directory, self.instance) {
                Err(HostError::Busy(_)) if tries < RESULT_TRIES => tries += 1,
                writer => break writer?,
            }
        };
        let mut journal = writer.read()?;
        let row = journal
            .row(&expected.id)
            .filter(|row| *row == expected)
            .cloned()
            .ok_or_else(unavailable)?;
        let row = change(&mut journal, row)?;
        writer.save(&journal, || true)?;
        Ok(row)
    }
}

/// The excluded message. An ID that does not fit the wire is shown as its
/// digest.
fn message_target(message: &ItemId) -> AssistantIntentTarget {
    let named = |id: String| AssistantIntentTarget {
        kind: AssistantIntentTargetKind::Conversation,
        label: label(&id, &id),
        id,
        revision: None,
    };
    let target = named(message.as_str().to_owned());
    if target.valid() {
        target
    } else {
        named(ContentDigest::of(message.as_str().as_bytes()).to_string())
    }
}

fn replaced(journal: &mut Journal, row: Row) -> Result<Row, HostError> {
    let id = row.id.clone();
    journal.put(row)?;
    journal.row(&id).cloned().ok_or_else(unavailable)
}

fn finished(journal: &mut Journal, mut row: Row, done: Done) -> Result<Row, HostError> {
    row.phase = match done {
        Done::Applied { target, receipt } => {
            row.receipt = Some(AssistantIntentReceipt {
                target,
                receipt,
                recorded_at: Timestamp::now(),
            });
            Phase::Applied
        }
        Done::Failed => Phase::Failed,
        Done::Uncertain => Phase::Uncertain,
    };
    replaced(journal, row)
}

#[cfg(test)]
mod conversation_tests {
    use harw_protocol::uia::{
        AssistantAutomationAction, AssistantAutomationReply, AssistantLearningControlReply,
        AssistantMemoryAction, AssistantMemoryReply, AssistantNotebook2Action,
        AssistantNotebook2Reply, AssistantPersonaEditorAction, AssistantPersonaEditorReply,
        AssistantSchedulingAction, AssistantSchedulingReply, AssistantWatchesAction,
        AssistantWatchesReply, AssistantWorkControlAction, AssistantWorkControlReply,
    };

    use super::{targets::Failure, *};
    use crate::{
        personal_uia_intents::Draft,
        personal_uia_policy::tests::{TestResult, instance},
        personal_uia_provision::{STORE, open_private},
    };

    /// One shown note of its own message.
    fn shown(
        journal: &mut Journal,
        key: &AssistantInstanceKey,
        thread: Option<&AssistantThreadId>,
        reply: &ItemId,
        phase: Phase,
    ) -> TestResult<String> {
        let draft = Draft {
            body: Body::Note {
                text: "Tomatoes".into(),
            },
            question: (phase == Phase::NeedsAnswer).then_some(Question::Schedule),
            candidates: Vec::new(),
        };
        let digest = ContentDigest::of(b"message");
        let now = Timestamp::now();
        let mut row = Row::new(key, &ItemId::new(), digest, draft, None, now)?;
        row.thread = thread.cloned();
        journal.add(row.clone());
        row.head = Some(reply.clone());
        row.phase = phase;
        if phase == Phase::Started {
            row.effect = Some(Effect {
                request_id: "started".into(),
                started_at: now,
                note: None,
            });
        }
        let id = row.id.clone();
        journal.put(row)?;
        Ok(id)
    }

    type Asked<T> = Result<T, Failure>;

    /// Answers nothing, because a list asks a feature only for the block.
    struct Silent;

    impl Ports for Silent {
        fn persona(&self, _: AssistantPersonaEditorAction) -> Asked<AssistantPersonaEditorReply> {
            Err(Failure::Missing)
        }

        fn learning(
            &self,
            _: AssistantLearningControlAction,
        ) -> Asked<AssistantLearningControlReply> {
            Err(Failure::Missing)
        }

        fn memory(
            &self,
            _: Option<NonZeroU64>,
            _: AssistantMemoryAction,
        ) -> Asked<AssistantMemoryReply> {
            Err(Failure::Missing)
        }

        fn notebook(
            &self,
            _: Option<NonZeroU64>,
            _: AssistantNotebook2Action,
        ) -> Asked<AssistantNotebook2Reply> {
            Err(Failure::Missing)
        }

        fn automation(
            &self,
            _: Option<NonZeroU64>,
            _: AssistantAutomationAction,
        ) -> Asked<AssistantAutomationReply> {
            Err(Failure::Missing)
        }

        fn scheduling(
            &self,
            _: Option<NonZeroU64>,
            _: AssistantSchedulingAction,
        ) -> Asked<AssistantSchedulingReply> {
            Err(Failure::Missing)
        }

        fn work(&self, _: AssistantWorkControlAction) -> Asked<AssistantWorkControlReply> {
            Err(Failure::Missing)
        }

        fn watches(
            &self,
            _: Option<NonZeroU64>,
            _: AssistantWatchesAction,
        ) -> Asked<AssistantWatchesReply> {
            Err(Failure::Missing)
        }

        fn admits_work(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_list_holds_one_conversation_and_only_what_its_client_can_read() -> TestResult {
        let (_root, remote, record) = instance()?;
        let directory = open_private(&remote.join(STORE))?;
        let key = &record.instance;
        let thread = AssistantThreadId::parse("holiday").map_err(|_| "thread")?;
        let reply = ItemId::new();
        let now = Timestamp::now();
        let mut journal = Journal::default();
        let first = shown(&mut journal, key, None, &reply, Phase::Pending)?;
        let later = shown(&mut journal, key, None, &reply, Phase::Pending)?;
        let last = shown(&mut journal, key, None, &reply, Phase::Pending)?;
        let named = shown(&mut journal, key, Some(&thread), &reply, Phase::Pending)?;
        let reflect = Row {
            body: Body::Reflect {
                text: "Tomatoes".into(),
                due_at: Some(now),
                time_zone: "UTC".into(),
                repeat: None,
            },
            ..journal.row(&later).cloned().ok_or("missing row")?
        };
        journal.put(reflect)?;
        Writer::begin(&directory, key)?.save(&journal, || true)?;

        let running = Running::default();
        let desk = Desk {
            directory: &directory,
            instance: key,
            ports: &Silent,
            running: &running,
            device: ContentDigest::of(b"device"),
            binding: ContentDigest::of(b"binding"),
            writable: true,
            key: &[7; 32],
            now: Timestamp::now(),
            until: Timestamp::MAX,
        };
        let listed = |action: Action| -> TestResult<Vec<String>> {
            match desk.run(&action, &|| true)?.0 {
                Outcome::Proposals { rows, .. } => Ok(rows.into_iter().map(|row| row.id).collect()),
                _ => Err("expected the list".into()),
            }
        };
        let list = |thread: Option<&AssistantThreadId>, offset| Action::List {
            thread: thread.cloned(),
            include_closed: false,
            offset,
            expected: None,
        };
        let all = |thread: Option<&AssistantThreadId>| Action::ListAll {
            thread: thread.cloned(),
            include_closed: false,
            offset: 0,
            expected: None,
        };
        assert_eq!(listed(list(None, 0))?, [last.clone(), first.clone()]);
        // The row that is left out does not count for the offset either.
        assert_eq!(listed(list(None, 1))?, [first.clone()]);
        assert_eq!(listed(all(None))?, [last, later.clone(), first]);
        assert_eq!(listed(list(Some(&thread), 0))?, [named.clone()]);
        assert_eq!(listed(all(Some(&thread)))?, [named]);

        // A later kind whose time passed asks again like a reminder.
        let row = desk.journal()?.row(&later).cloned().ok_or("missing row")?;
        desk.ask_again(&row, Question::Time, &|| true)?;
        let asked = desk.journal()?.row(&later).cloned().ok_or("missing row")?;
        assert_eq!(asked.phase, Phase::NeedsAnswer);
        assert_eq!(asked.question, Some(Question::Time));
        assert!(matches!(asked.body, Body::Reflect { due_at: None, .. }));
        Ok(())
    }

    #[test]
    fn only_a_waiting_proposal_of_that_reply_and_conversation_ends() -> TestResult {
        let (_root, remote, record) = instance()?;
        let directory = open_private(&remote.join(STORE))?;
        let key = &record.instance;
        let thread = AssistantThreadId::parse("holiday").map_err(|_| "thread")?;
        let reply = ItemId::new();
        // Without a file there is nothing to end, and none is written.
        withdraw(&directory, key, None, &reply, || false)?;

        let mut journal = Journal::default();
        let pending = shown(&mut journal, key, None, &reply, Phase::Pending)?;
        let asked = shown(&mut journal, key, None, &reply, Phase::NeedsAnswer)?;
        let started = shown(&mut journal, key, None, &reply, Phase::Started)?;
        let other = shown(&mut journal, key, None, &ItemId::new(), Phase::Pending)?;
        let named = shown(&mut journal, key, Some(&thread), &reply, Phase::Pending)?;
        Writer::begin(&directory, key)?.save(&journal, || true)?;

        let phases = || -> TestResult<Vec<Phase>> {
            let journal = storage::read(&directory, key)?;
            [&pending, &asked, &started, &other, &named]
                .into_iter()
                .map(|id| Ok(journal.row(id).ok_or("missing row")?.phase))
                .collect()
        };
        let before = phases()?;
        assert!(withdraw(&directory, key, None, &reply, || false).is_err());
        assert_eq!(phases()?, before);

        withdraw(&directory, key, None, &reply, || true)?;
        let after = [
            Phase::Retracted,
            Phase::Retracted,
            Phase::Started,
            Phase::Pending,
            Phase::Pending,
        ];
        assert_eq!(phases()?, after);

        // Nothing waits there any more, so nothing is written.
        withdraw(&directory, key, None, &reply, || false)?;
        withdraw(&directory, key, Some(&thread), &reply, || true)?;
        assert_eq!(phases()?[4], Phase::Retracted);
        Ok(())
    }
}
