//! The list of conversations for owner devices. Reading needs the device
//! grant. A change also needs its right to send messages, which is checked
//! again directly before the commit and before the reply leaves. The host
//! calls this under the shared catalog lock, so nothing here may take the
//! exclusive one.

#[cfg(test)]
mod tests;

use std::{collections::HashMap, fs::File, num::NonZeroU64, sync::Arc, time::Instant};

use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_REVIEW_SECS, ASSISTANT_THREADS_PAGE, AssistantCapability, AssistantInstanceRef,
        AssistantThreadChange as Change, AssistantThreadId, AssistantThreadRefusal as Refusal,
        AssistantThreadRow, AssistantThreadsAction as Action, AssistantThreadsReply as Reply,
        AssistantThreadsRequest as Request, AssistantThreadsResult as Outcome,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority as _, AssistantNotebookWitness,
    AssistantThreadsProvider, HostError, SessionHost,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use harw_types::{ContentDigest, ThreadId};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use super::storage::{self, MAX_NAMED, Mark, Row, Threads, Writer, new_id};
use crate::{
    personal_uia_grant::{require_delegate_owner, require_permanent_owner},
    personal_uia_workbench::setup::{Source, identity},
};

/// The carrier also needs room for its own envelope.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;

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

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Served>,
    catalog: Arc<PersonalUiaCatalog>,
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
    host.install_persistent_uia_threads(Arc::new(Fleet {
        instances,
        catalog,
        key,
    }))
}

impl AssistantThreadsProvider for Fleet {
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
        visit.execute(&self.catalog, &self.key, request, attached)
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

    /// Whoever may send into a conversation may also open and name one. The
    /// configuration of the assistant is not touched.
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
            "harw.personal-uia.threads.device/v1",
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
        catalog: &PersonalUiaCatalog,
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
            catalog,
            record: &self.record,
            device: device(&self.member)?,
            binding: self.binding()?,
            writable,
            key,
            now,
            until,
        };
        let live = || {
            attached() && self.current().is_ok() && self.writable() && fresh(started, now, until)
        };
        let (result, threads) = desk.run(&request.action, &live)?;
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            revision: threads.revision,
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
            threads,
            writable,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

/// The device across its grants. A renewed grant keeps the last conversation.
fn device(member: &VerifiedUserMembership) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.threads.selection/v1",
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

struct Witness {
    visit: Visit,
    /// The state after a commit, never the one before it.
    threads: Threads,
    writable: bool,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    fn holds(&self) -> Result<bool, HostError> {
        let visit = &self.visit;
        visit.current()?;
        let directory = &visit.served.source.directory;
        Ok(visit.writable() == self.writable
            && storage::read(directory, &visit.record.instance)? == self.threads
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
    catalog: &'a PersonalUiaCatalog,
    record: &'a PersonalUiaRecord,
    device: ContentDigest,
    binding: ContentDigest,
    writable: bool,
    key: &'a [u8; 32],
    now: Timestamp,
    until: Timestamp,
}

struct Apply<'a> {
    change: &'a Change,
    review: &'a str,
    review_until: Timestamp,
    request_id: &'a str,
}

/// What a permitted change starts from: nothing for a new conversation.
enum Subject<'a> {
    New,
    Row(&'a Row),
}

fn refused(reason: Refusal) -> Outcome {
    Outcome::Refused { reason }
}

impl Desk<'_> {
    fn run(
        &self,
        action: &Action,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Threads), HostError> {
        match action {
            Action::Apply {
                change,
                review,
                review_until,
                request_id,
            } if self.writable => {
                return self.apply(
                    &Apply {
                        change,
                        review,
                        review_until: *review_until,
                        request_id,
                    },
                    live,
                );
            }
            Action::Select { thread } if self.writable => {
                return self.select(thread.as_ref(), live);
            }
            _ => {}
        }
        let threads = storage::read(self.directory, &self.record.instance)?;
        let outcome = match action {
            Action::List { expected, .. }
                if expected.is_some_and(|expected| expected != threads.revision) =>
            {
                Outcome::Conflict {}
            }
            Action::List {
                archived, offset, ..
            } => self.view(&threads, *archived, *offset)?,
            Action::Preview { change } if self.writable => match subject(&threads, change) {
                Ok(subject) => Outcome::Review {
                    review: self.review(&threads, &subject, change, self.until)?,
                    review_until: self.until,
                },
                Err(outcome) => outcome,
            },
            Action::Preview { .. } | Action::Apply { .. } | Action::Select { .. } => {
                Outcome::Protected {}
            }
        };
        Ok((outcome, threads))
    }

    /// The canonical conversation is the first row of the first page. The
    /// others follow in the order of their creation.
    fn view(&self, threads: &Threads, archived: bool, offset: u16) -> Result<Outcome, HostError> {
        let canonical = AssistantThreadRow {
            thread: None,
            name: None,
            revision: 0,
            created_at: self.past(self.record.created_at),
            last_message_at: None,
            archived: false,
        };
        let listed: Vec<_> = std::iter::once(canonical)
            .chain(
                threads
                    .rows
                    .iter()
                    .filter(|row| archived || !row.archived)
                    .map(|row| self.shown(row)),
            )
            .collect();
        let rows: Vec<_> = listed
            .iter()
            .skip(usize::from(offset))
            .take(ASSISTANT_THREADS_PAGE)
            .cloned()
            .collect();
        let end = usize::from(offset) + rows.len();
        let next_offset = if !rows.is_empty() && end < listed.len() {
            Some(u16::try_from(end).map_err(|_| HostError::Revoked)?)
        } else {
            None
        };
        Ok(Outcome::View {
            rows,
            next_offset,
            active: threads.active(self.device).cloned(),
        })
    }

    /// The time of the last message is not known here, and it is not guessed.
    fn shown(&self, row: &Row) -> AssistantThreadRow {
        AssistantThreadRow {
            thread: Some(row.id.clone()),
            name: Some(row.name.clone()),
            revision: row.revision,
            created_at: self.past(Some(row.created_at)),
            last_message_at: None,
            archived: row.archived,
        }
    }

    /// A time after a change of the clock counts as unknown.
    fn past(&self, time: Option<Timestamp>) -> Option<Timestamp> {
        time.filter(|time| *time <= self.now)
    }

    /// Only this process can create a review, and it covers the exact device
    /// grant, the list and the thread it saw, the change and the end of the
    /// review.
    fn review(
        &self,
        threads: &Threads,
        subject: &Subject<'_>,
        change: &Change,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let revision = match subject {
            Subject::New => 0,
            Subject::Row(row) => row.revision,
        };
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.threads.review/v1",
            self.binding,
            threads.revision,
            revision,
            change,
            until,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(blake3::keyed_hash(self.key, &bytes).to_hex().to_string())
    }

    /// The whole change happens under the lock of the list. An uncertain write
    /// is an error and is never repeated here. The request ID finds its result
    /// later.
    fn apply(
        &self,
        request: &Apply<'_>,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Threads), HostError> {
        let writer = Writer::begin(self.directory, &self.record.instance)?;
        let old = writer.read()?;
        let id = digest(&(
            "harw.personal-uia.threads.request/v1",
            &self.record.instance,
            self.device,
            request.request_id,
        ))?;
        let content = digest(&(request.change, request.review, request.review_until))?;
        if let Some(mark) = old.committed(id) {
            // One request ID names one change for ever.
            if mark.content != content {
                return Err(HostError::Revoked);
            }
            let row = old
                .row(mark.thread.as_str())
                .map(|row| self.shown(row))
                .ok_or(HostError::Revoked)?;
            return Ok((
                Outcome::Applied {
                    row,
                    replayed: true,
                },
                old,
            ));
        }
        let row = match subject(&old, request.change) {
            Err(outcome) => return Ok((outcome, old)),
            Ok(subject) => {
                self.confirm(&old, &subject, request)?;
                self.changed(&subject, request.change)?
            }
        };
        let authorized = || live() && Timestamp::now() < request.review_until;
        if !authorized() {
            return Err(HostError::Revoked);
        }
        if matches!(request.change, Change::Create { .. }) {
            // First the session, so that a listed conversation always has one.
            // A reservation without a list entry shows nothing.
            self.catalog
                .reserve_thread_session(self.record, &ThreadId::from_str(row.id.as_str()))?;
        }
        let shown = self.shown(&row);
        let mark = Mark {
            id,
            content,
            thread: row.id.clone(),
        };
        let stored = old.commit(row, mark)?;
        writer.save(&stored, authorized)?;
        Ok((
            Outcome::Applied {
                row: shown,
                replayed: false,
            },
            stored,
        ))
    }

    fn confirm(
        &self,
        old: &Threads,
        subject: &Subject<'_>,
        request: &Apply<'_>,
    ) -> Result<(), HostError> {
        let latest = self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?;
        let review = self.review(old, subject, request.change, request.review_until)?;
        if request.review_until <= self.now
            || request.review_until > latest
            || !bool::from(request.review.as_bytes().ct_eq(review.as_bytes()))
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn changed(&self, subject: &Subject<'_>, change: &Change) -> Result<Row, HostError> {
        let next = |row: &Row| -> Result<Row, HostError> {
            Ok(Row {
                revision: row.revision.checked_add(1).ok_or(HostError::Revoked)?,
                ..row.clone()
            })
        };
        match (subject, change) {
            (Subject::New, Change::Create { name }) => Ok(Row {
                id: new_id()?,
                name: name.clone(),
                revision: 1,
                archived: false,
                created_at: self.now,
            }),
            (Subject::Row(row), Change::Rename { name, .. }) => Ok(Row {
                name: name.clone(),
                ..next(row)?
            }),
            (Subject::Row(row), Change::SetArchived { archived, .. }) => Ok(Row {
                archived: *archived,
                ..next(row)?
            }),
            _ => Err(HostError::Revoked),
        }
    }

    /// Moves only the pointer of this device. It is no grant, and the revision
    /// of the list stays.
    fn select(
        &self,
        thread: Option<&AssistantThreadId>,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Threads), HostError> {
        let writer = Writer::begin(self.directory, &self.record.instance)?;
        let old = writer.read()?;
        if let Some(thread) = thread {
            match old.row(thread.as_str()) {
                None => return Ok((refused(Refusal::Unknown), old)),
                Some(row) if row.archived => return Ok((refused(Refusal::Archived), old)),
                Some(_) => {}
            }
        }
        let outcome = Outcome::Selected {
            thread: thread.cloned(),
        };
        if old.selection(self.device) == thread {
            return Ok((outcome, old));
        }
        let stored = old.select(self.device, thread);
        writer.save(&stored, live)?;
        Ok((outcome, stored))
    }
}

/// `Err` holds the answer when there is nothing to review.
fn subject<'a>(threads: &'a Threads, change: &Change) -> Result<Subject<'a>, Outcome> {
    let found = |id: &AssistantThreadId| {
        threads
            .row(id.as_str())
            .ok_or_else(|| refused(Refusal::Unknown))
    };
    match change {
        Change::Create { .. } if threads.rows.len() >= MAX_NAMED => Err(refused(Refusal::TooMany)),
        Change::Create { .. } => Ok(Subject::New),
        Change::Rename {
            thread, expected, ..
        } => {
            let row = found(thread)?;
            if row.archived {
                Err(refused(Refusal::Archived))
            } else if row.revision != *expected {
                Err(Outcome::Conflict {})
            } else {
                Ok(Subject::Row(row))
            }
        }
        Change::SetArchived {
            thread,
            expected,
            archived,
        } => {
            let row = found(thread)?;
            if row.revision != *expected || row.archived == *archived {
                Err(Outcome::Conflict {})
            } else {
                Ok(Subject::Row(row))
            }
        }
    }
}
