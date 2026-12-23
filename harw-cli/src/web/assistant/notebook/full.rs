//! Complete notes with title, tags, checklist and linked schedules. The
//! session keeps handles, names, revisions, digests and the host's own review
//! only. The browser repeats the exact edit when it confirms.

use harw_protocol::{
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{ASSISTANT_REMINDER_BYTES, AssistantNoteAuthor},
};
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantLinkedSchedule, AssistantNoteContent, AssistantNoteLink, AssistantNoteLinkRef,
    AssistantNoteRelation, AssistantNoteRelationKind as Related, AssistantNoteTarget,
    AssistantNotebook2Action as FullAction, AssistantNotebook2Change as FullChange,
    AssistantNotebook2Edit as Edit, AssistantNotebook2Result as FullOutcome, AssistantNotebook2Row,
    AssistantScheduleChoice as Choice, RemoteConnectStage,
};
use jiff::Timestamp;

use super::{
    targets::{Named, Source, link_ref, linking},
    *,
};

/// Request identity, review and frame around one change.
const ENVELOPE_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct State {
    next: Option<(String, FullAction)>,
    /// Always a read and the digest of its observed answer.
    observation: Option<(FullAction, blake3::Hash)>,
    review: Option<Proposal>,
    /// Handles of the open note for its links and what they can point to.
    pub(super) named: Vec<(String, Named)>,
    pub(super) pages: Option<(String, Source)>,
    /// The confirmed link, fact or task until its answer. Without one, only
    /// this exact confirmation may be repeated.
    sent: Option<Proposal>,
}

impl State {
    /// An observed read without an open proposal.
    pub(super) fn settled(&self) -> bool {
        self.observation.is_some() && self.review.is_none()
    }

    pub(super) fn retire(&mut self) {
        self.review = None;
        self.sent = None;
    }

    /// Another note or list. No handle of the former note stays valid.
    fn forget(&mut self) {
        self.named.clear();
        self.pages = None;
    }
}

/// The change without its content, and the host review that covers it.
#[derive(Clone)]
struct Proposal {
    handle: String,
    id: String,
    expected: u64,
    delete: bool,
    /// Space and name of the new fact.
    space_fact: Option<(String, String)>,
    schedules: Option<Choice>,
    affected: usize,
    proof: blake3::Hash,
    host: String,
    host_until: Timestamp,
    until: Instant,
}

enum FullStep {
    List,
    Open {
        id: String,
        revision: u64,
        protected: bool,
    },
    /// Beside the open note, which stays as observed.
    Related,
    Renew,
    Preview,
    Confirm,
}

/// Only a refused session of a first read means that the host holds no
/// complete notebook for this device. `Failure::from` no longer tells.
fn absent(error: &SdkError) -> bool {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error)) => {
            error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    Connect::AuthorityDenied | Connect::UnsupportedRoute | Connect::Protocol
                )
        }
        SdkError::Rollover(RolloverFailure::Unsupported) => true,
        _ => false,
    }
}

/// An older host answers a read it does not know like a malformed request.
fn unknown_read(error: &SdkError) -> bool {
    matches!(error, SdkError::RemoteCall(Call::Protocol))
}

fn exact(change: FullChange) -> Result<FullChange> {
    let bytes = Zeroizing::new(serde_json::to_vec(&change).map_err(|_| Failure::Invalid)?);
    if !change.valid() || bytes.len() > MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - ENVELOPE_BYTES {
        return Err(Failure::Invalid);
    }
    Ok(change)
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| Failure::Invalid)
}

fn schedule_rows(rows: &[AssistantLinkedSchedule]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            json!({"id":row.id,"revision":row.revision.to_string(),"kind":row.kind,
                "status":row.status,"next_due":row.next_due,"busy":row.busy})
        })
        .collect()
}

/// Without the target. It is opaque and stays here. `unlink` is a handle of
/// this visit, or null if the row cannot be removed by itself.
fn link_rows(full: &mut State, rows: &[AssistantNoteLink], editable: bool) -> Result<Vec<Value>> {
    let text = |revision: Option<u64>| revision.map(|value| value.to_string());
    rows.iter()
        .map(|row| {
            let unlink = link_ref(rows, row)
                .filter(|_| editable)
                .map(|link| full.name(Named::Link(link)))
                .transpose()?;
            Ok(
                json!({"kind":row.kind,"revision":text(row.revision),"unlink":unlink,
                "current_revision":text(row.current_revision),"state":row.state}),
            )
        })
        .collect()
}

/// Only the links of the open note itself can be removed here.
fn relation_rows(
    full: &mut State,
    rows: &[AssistantNoteRelation],
    editable: bool,
) -> Result<Vec<Value>> {
    rows.iter()
        .map(|row| {
            let own = editable && !row.incoming && row.kind == Related::Note;
            let unlink = own
                .then(|| {
                    let id = row.id.clone();
                    full.name(Named::Target(AssistantNoteTarget::Note { id }))
                })
                .transpose()?;
            Ok(
                json!({"kind":row.kind,"id":row.id,"incoming":row.incoming,"state":row.state,
                "unlink":unlink}),
            )
        })
        .collect()
}

/// A read only release cannot tell why a note is not editable. Only a real
/// limit of the note itself counts as protection.
fn full_note(row: &AssistantNotebook2Row, writable: bool) -> Result<(Entry, Value)> {
    let entry = Entry {
        handle: token()?,
        id: row.id.clone(),
        revision: row.revision,
        protected: !row.editable && (writable || row.author != AssistantNoteAuthor::Owner),
    };
    let value = json!({
        "handle":entry.handle,"id":row.id,"revision":row.revision.to_string(),
        "author":row.author,"title":row.title,"excerpt":row.excerpt,"updated_at":row.updated_at,
        "pinned":row.pinned,"archived":row.archived,"protected":entry.protected,
        "tags":row.tags,"checklist_total":row.checklist_total,
        "checklist_done":row.checklist_done,"schedules":row.schedules,
        "link_state":row.link_state,
    });
    Ok((entry, value))
}

impl Notebook {
    fn full_change(&self, operation: Op) -> Result<FullChange> {
        if self.share.as_ref().is_none_or(|share| !share.writable) {
            return Err(Failure::Review);
        }
        let (note, (topic, edit), schedules) = match operation {
            Op::PreviewFullCreate { id, content } => {
                let listed = self
                    .full
                    .as_ref()
                    .and_then(|full| full.observation.as_ref())
                    .is_some_and(|(action, _)| matches!(action, FullAction::List { .. }));
                if !listed {
                    return Err(Failure::Review);
                }
                return exact(FullChange {
                    id,
                    expected: 0,
                    edit: Edit::Save {
                        content: parse::<AssistantNoteContent>(content)?,
                    },
                    schedules: None,
                });
            }
            Op::PreviewFull {
                note,
                edit,
                schedules,
            } => (
                note,
                self.resolve(edit)?,
                match schedules.as_deref() {
                    None => None,
                    Some("cancel") => Some(Choice::Cancel),
                    Some("detach") => Some(Choice::Detach),
                    Some(_) => return Err(Failure::Invalid),
                },
            ),
            Op::PreviewDelete { note } => (note, (None, Edit::Delete {}), None),
            _ => return Err(Failure::Review),
        };
        let row = self
            .opened
            .as_ref()
            .filter(|row| row.handle == note && !row.protected)
            .ok_or(Failure::Review)?;
        // The link of a topic is a change of that topic at its shown revision.
        let (id, expected) = topic.unwrap_or_else(|| (row.id.clone(), row.revision));
        exact(FullChange {
            id,
            expected,
            edit,
            schedules,
        })
    }

    /// Uses up the proposal, even with another edit.
    fn confirmed(
        &mut self,
        proposal: Option<Proposal>,
        review: &str,
        topic: Option<(String, u64)>,
        edit: Edit,
    ) -> Result<(FullAction, FullStep)> {
        let proposal = proposal.ok_or(Failure::Review)?;
        if topic.is_some_and(|topic| topic != (proposal.id.clone(), proposal.expected)) {
            return Err(Failure::Review);
        }
        let kept = linking(&edit).then(|| proposal.clone());
        let action = proposal.confirm(review, edit)?;
        self.full.as_mut().ok_or(Failure::Review)?.sent = kept;
        Ok((action, FullStep::Confirm))
    }

    /// The unanswered proposal, open again for the same confirmation only.
    fn repeat(&mut self) -> Option<&Proposal> {
        let full = self.full.as_mut()?;
        full.review = full
            .sent
            .take()
            .filter(|proposal| proposal.until > Instant::now());
        full.review.as_ref()
    }

    fn full_plan(&mut self, operation: Op) -> Result<(FullAction, FullStep)> {
        if let Op::List { query, archived } = operation {
            *self = Self {
                full: Some(State::default()),
                ..Self::default()
            };
            let action = FullAction::List {
                query,
                archived,
                offset: 0,
            };
            return Ok((action, FullStep::List));
        }
        if self
            .share
            .as_ref()
            .is_none_or(|share| share.until <= Instant::now())
        {
            return Err(Failure::Page);
        }
        let full = self.full.as_mut().ok_or(Failure::Review)?;
        // Every interaction consumes the preceding proposal, as in the first
        // version.
        let proposed = full.review.take();
        full.sent = None;
        Ok(match operation {
            Op::More { cursor } => {
                let (_, action) = full
                    .next
                    .take()
                    .filter(|(token, _)| token == &cursor)
                    .ok_or(Failure::Page)?;
                (action, FullStep::List)
            }
            Op::Get { note } => {
                let row = self
                    .rows
                    .iter()
                    .find(|row| row.handle == note)
                    .ok_or(Failure::Page)?;
                (
                    FullAction::Get { id: row.id.clone() },
                    FullStep::Open {
                        id: row.id.clone(),
                        revision: row.revision,
                        protected: row.protected,
                    },
                )
            }
            Op::Related { note } => {
                let row = self
                    .opened
                    .as_ref()
                    .filter(|row| row.handle == note)
                    .ok_or(Failure::Page)?;
                (
                    FullAction::Relations { id: row.id.clone() },
                    FullStep::Related,
                )
            }
            Op::Renew {} => {
                let (action, _) = full.observation.as_ref().ok_or(Failure::Page)?;
                (action.clone(), FullStep::Renew)
            }
            Op::ApplyFull { review, edit } => {
                let (topic, edit) = self.resolve(edit)?;
                // Both need the code of the owner device.
                if matches!(edit, Edit::Delete {} | Edit::Remember { .. }) {
                    return Err(Failure::Review);
                }
                self.confirmed(proposed, &review, topic, edit)?
            }
            Op::Delete { review } => self.confirmed(proposed, &review, None, Edit::Delete {})?,
            Op::Remember { review } => {
                let (space, fact) = proposed
                    .as_ref()
                    .and_then(|proposal| proposal.space_fact.clone())
                    .ok_or(Failure::Review)?;
                self.confirmed(proposed, &review, None, Edit::Remember { space, fact })?
            }
            operation => {
                let change = self.full_change(operation)?;
                (FullAction::Preview { change }, FullStep::Preview)
            }
        })
    }

    /// The displayed answer. Without an observation the session keeps
    /// nothing of this notebook.
    fn full_project(
        &mut self,
        action: FullAction,
        step: FullStep,
        result: FullOutcome,
        review_until: Option<Instant>,
    ) -> Result<Value> {
        let proof = stamp(&result)?;
        let writable = self.share.as_ref().is_some_and(|share| share.writable);
        let editable = writable && self.opened.as_ref().is_some_and(|row| !row.protected);
        let full = self.full.as_mut().ok_or(Failure::Changed)?;
        match (step, result) {
            (FullStep::Renew, _) => {
                if full
                    .observation
                    .as_ref()
                    .is_some_and(|(_, expected)| *expected == proof)
                {
                    return Ok(json!({"status":"renewed"}));
                }
                full.observation = None;
                Ok(json!({"status":"changed"}))
            }
            // Neither the open note nor its observation changes.
            (
                FullStep::Related,
                FullOutcome::Relations {
                    id,
                    rows,
                    removed,
                    more,
                },
            ) => {
                // The host removes one of them only while there is just one.
                let gone = Named::Link(AssistantNoteLinkRef::Withdrawn { link: None });
                let unlink_removed = (editable && removed == 1)
                    .then(|| full.name(gone))
                    .transpose()?;
                Ok(json!({
                    "status":"related","full":true,"id":id,"supported":true,
                    "rows":relation_rows(full, &rows, editable)?,"removed":removed,"more":more,
                    "unlink_removed":unlink_removed,
                }))
            }
            (FullStep::List, FullOutcome::Notes { rows, next_offset }) => {
                let FullAction::List {
                    query, archived, ..
                } = &action
                else {
                    return Err(Failure::Changed);
                };
                self.opened = None;
                self.reminder = None;
                self.rows.clear();
                full.forget();
                let mut data = Vec::new();
                for row in &rows {
                    let (entry, value) = full_note(row, writable)?;
                    self.rows.push(entry);
                    data.push(value);
                }
                full.next = next_offset
                    .map(|offset| {
                        let next = FullAction::List {
                            query: query.clone(),
                            archived: *archived,
                            offset,
                        };
                        token().map(|handle| (handle, next))
                    })
                    .transpose()?;
                let more = full.next.as_ref().map(|(handle, _)| handle.clone());
                full.observation = Some((action, proof));
                Ok(json!({"status":"notes","full":true,"rows":data,"more":more}))
            }
            (
                FullStep::Open {
                    id,
                    revision,
                    protected,
                },
                FullOutcome::Note {
                    note,
                    content,
                    schedules,
                    links,
                },
            ) => {
                let (entry, data) = full_note(&note, writable)?;
                if entry.id != id || entry.revision != revision || entry.protected != protected {
                    full.observation = None;
                    return Ok(json!({"status":"changed"}));
                }
                full.observation = Some((action, proof));
                full.next = None;
                full.forget();
                let links = link_rows(full, &links, writable && !entry.protected)?;
                self.rows.clear();
                // The reminder review still covers plain notes only.
                self.reminder = (!entry.protected
                    && !note.archived
                    && note.author == AssistantNoteAuthor::Owner
                    && content.title.is_none()
                    && content.tags.is_empty()
                    && content.checklist.is_empty()
                    && schedules.is_empty()
                    && content.text.len() <= ASSISTANT_REMINDER_BYTES)
                    .then(|| blake3::hash(content.text.as_bytes()));
                self.opened = Some(entry);
                Ok(json!({
                    "status":"note","full":true,"note":data,"text":content.text,
                    "checklist":content.checklist,"schedules":schedule_rows(&schedules),
                    "links":links,
                }))
            }
            (
                FullStep::Preview,
                FullOutcome::Review {
                    review,
                    review_until: host_until,
                    schedules,
                },
            ) => {
                let FullAction::Preview { change } = action else {
                    return Err(Failure::Changed);
                };
                let handle = token()?;
                let delete = matches!(change.edit, Edit::Delete {});
                let space_fact = match &change.edit {
                    Edit::Remember { space, fact } => Some((space.clone(), fact.clone())),
                    _ => None,
                };
                let data = json!({
                    "status":"review","full":true,"review":handle,"id":change.id,
                    "expected":change.expected.to_string(),"delete":delete,
                    "choice":change.schedules,"schedules":schedule_rows(&schedules),
                });
                full.review = Some(Proposal {
                    handle,
                    proof: stamp(&change)?,
                    id: change.id,
                    expected: change.expected,
                    delete,
                    space_fact,
                    schedules: change.schedules,
                    affected: schedules.len(),
                    host: review,
                    host_until,
                    until: review_until.ok_or(Failure::Changed)?,
                });
                Ok(data)
            }
            // Nothing changed and the open note stays usable for the choice.
            (FullStep::Preview, FullOutcome::ChoiceRequired { id, schedules }) => Ok(json!({
                "status":"choice","full":true,"id":id,"schedules":schedule_rows(&schedules),
            })),
            (FullStep::Preview | FullStep::Confirm, FullOutcome::Protected { id }) => {
                full.observation = None;
                let linked = matches!(
                    &action,
                    FullAction::Preview { change } | FullAction::Apply { change, .. }
                        if linking(&change.edit)
                );
                if linked {
                    // The host keeps to itself whether the target exists.
                    return Ok(json!({"status":"protected","id":id,"linking":true}));
                }
                Ok(json!({"status":"protected","id":id}))
            }
            (FullStep::Preview, FullOutcome::Conflict { .. })
            | (FullStep::Confirm, FullOutcome::ChoiceRequired { .. }) => {
                full.observation = None;
                Ok(json!({"status":"changed"}))
            }
            (
                FullStep::Confirm,
                FullOutcome::Conflict {
                    id,
                    current_revision,
                },
            ) => {
                full.observation = None;
                Ok(json!({
                    "status":"conflict","id":id,"current":current_revision.map(|v|v.to_string()),
                }))
            }
            (
                FullStep::Confirm,
                FullOutcome::Applied {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                    ..
                },
            ) => {
                full.observation = None;
                Ok(json!({
                    "status":"saved","id":id,"revision":revision.to_string(),
                    "current":current_revision.to_string(),"replay":replay,"deleted":deleted,
                }))
            }
            (FullStep::Confirm, _) => Err(Failure::Unknown),
            _ => Err(Failure::Changed),
        }
    }
}

impl Proposal {
    fn confirm(self, handle: &str, edit: Edit) -> Result<FullAction> {
        if self.handle != handle || self.until <= Instant::now() {
            return Err(Failure::Review);
        }
        let change = FullChange {
            id: self.id,
            expected: self.expected,
            edit,
            schedules: self.schedules,
        };
        if stamp(&change)? != self.proof {
            return Err(Failure::Review);
        }
        Ok(FullAction::Apply {
            change,
            review: self.host,
            review_until: self.host_until,
        })
    }

    /// None if this change needs no code of the owner device.
    fn approval(&self, instance: &str) -> Option<pairing::Review> {
        (self.delete || self.space_fact.is_some()).then(|| pairing::Review {
            id: self.handle.clone(),
            summary: self.summary(instance),
        })
    }

    fn summary(&self, instance: &str) -> String {
        let schedules = match self.schedules {
            Some(_) if self.affected == 0 => String::new(),
            Some(Choice::Cancel) => format!(" · {} Termine beenden", self.affected),
            Some(Choice::Detach) => {
                format!(" · {} Termine mit geprüftem Text behalten", self.affected)
            }
            None => String::new(),
        };
        if let Some((space, fact)) = &self.space_fact {
            return format!(
                "UIA {instance} · Notiz {} Revision {} als Fakt {space}/{fact} speichern{schedules}",
                self.id, self.expected
            );
        }
        format!(
            "UIA {instance} · Notiz {} in Revision {} löschen{schedules}",
            self.id, self.expected
        )
    }
}

impl Session {
    /// Hands the operation back if the first version has to answer it. This
    /// happens for its own steps, and for a first list on a host that holds
    /// no complete notebook.
    pub(super) async fn notebook_full(
        &mut self,
        book: &mut Notebook,
        operation: Op,
        home: &Path,
        access: &BrowserAccess,
    ) -> Result<ControlFlow<Value, Op>> {
        let operation = match self.notebook_targets(book, operation, home).await? {
            ControlFlow::Break(data) => return Ok(ControlFlow::Break(data)),
            ControlFlow::Continue(operation) => operation,
        };
        let first = match &operation {
            Op::List { query, archived } => Some((query.clone(), *archived)),
            Op::PreviewFullCreate { .. }
            | Op::PreviewFull { .. }
            | Op::ApplyFull { .. }
            | Op::Targets { .. }
            | Op::Remember { .. } => None,
            Op::Scheduled {} | Op::Suggest { .. } | Op::ConfirmSuggestion { .. } => {
                return Ok(ControlFlow::Continue(operation));
            }
            _ if book.full.is_some() => None,
            _ => return Ok(ControlFlow::Continue(operation)),
        };
        let coded = match &operation {
            Op::Delete { review } | Op::Remember { review } => Some(review.clone()),
            _ => None,
        };
        let (action, step) = book.full_plan(operation)?;
        let writing = action.writes();
        let related = match (&action, &step) {
            (FullAction::Relations { id }, FullStep::Related) => Some(id.clone()),
            _ => None,
        };
        let Some(grant) = &self.permissions else {
            return Ok(ControlFlow::Break(json!({"status":"unavailable"})));
        };
        let start = Instant::now();
        if writing {
            if self.chat.pending()
                || book
                    .share
                    .as_ref()
                    .is_none_or(|share| !share.writable || share.until <= start)
            {
                return Err(Failure::Review);
            }
            if self.expires <= start
                || self.grant_until.is_none_or(|until| until <= start)
                || !self.binding.current(home)
            {
                return Err(Failure::Expired);
            }
        }
        if let Some(review) = coded {
            self.binding
                .authorize(
                    home,
                    &review,
                    access.code.as_deref().ok_or(Failure::Review)?,
                )
                .map_err(|_| Failure::Review)?;
        }
        let revision = book.share.as_ref().map(|share| share.revision);
        let reviewed_until = book.share.as_ref().map(|share| share.until);
        let reply = self
            .client
            .notebook2_if_current(
                &self.selection,
                grant.grant_revision,
                revision,
                action.clone(),
                || {
                    self.source.verify().is_ok()
                        && self.binding.current(home)
                        && self.expires > Instant::now()
                        && self.grant_until.is_some_and(|until| until > Instant::now())
                        && reviewed_until.is_none_or(|until| until > Instant::now())
                },
            )
            .await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                if let Some((query, archived)) = first
                    && absent(&error)
                {
                    *book = Notebook::default();
                    return Ok(ControlFlow::Continue(Op::List { query, archived }));
                }
                // The open note stays, and nothing is said about its references.
                if let Some(id) = &related
                    && unknown_read(&error)
                    && let Some(share) = &book.share
                {
                    let left = share.until.saturating_duration_since(start).as_millis();
                    let data = json!({"status":"related","full":true,"id":id,"supported":false,
                        "rows":[],"removed":0,"more":false,
                        "writable":share.writable,"valid_ms":left});
                    self.notebook = std::mem::take(book);
                    return Ok(ControlFlow::Break(data));
                }
                // Nothing was changed. An older host refuses the unknown edit
                // itself, so nothing is said about its target either.
                if let FullAction::Preview { change } = &action
                    && linking(&change.edit)
                    && unknown_read(&error)
                    && let (Some(share), Some(note)) = (&book.share, &book.opened)
                {
                    let left = share.until.saturating_duration_since(start).as_millis();
                    let data = json!({"status":"not_offered","full":true,"id":note.id,
                        "writable":share.writable,"valid_ms":left});
                    self.notebook = std::mem::take(book);
                    return Ok(ControlFlow::Break(data));
                }
                let instance = grant.instance.key.instance_id.as_str().to_owned();
                let reason = Failure::from(error);
                if matches!(reason, Failure::Denied | Failure::Unsupported) {
                    self.refresh_permissions().await?;
                }
                if writing {
                    let data = matches!(reason, Failure::Offline)
                        .then(|| self.notebook_repeat(book, home, &instance))
                        .flatten();
                    return Ok(ControlFlow::Break(
                        data.unwrap_or_else(|| json!({"status":"uncertain"})),
                    ));
                }
                return match reason {
                    Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                        Ok(ControlFlow::Break(json!({"status":"unavailable"})))
                    }
                    _ => Err(reason),
                };
            }
        };
        if reply.instance != grant.instance
            || reply.definition != grant.definition
            || reply.config_revision != grant.config_revision
            || reply.grant_revision != grant.grant_revision
            || reply.expires_at != grant.expires_at
            || book.share.as_ref().is_some_and(|share| {
                share.revision != reply.sharing_revision || share.writable != reply.writable
            })
        {
            return Err(Failure::Changed);
        }
        let deadline = grant_deadline(start, reply.checked_at, reply.expires_at)?;
        self.grant_until = Some(deadline.min(self.grant_until.ok_or(Failure::Changed)?));
        let mut until = deadline.min(self.expires).min(start + LEASE);
        let mut review_until = None;
        if let FullOutcome::Review {
            review_until: end, ..
        } = &reply.result
        {
            until = until.min(grant_deadline(start, reply.checked_at, *end)?);
            review_until = Some(until);
        }
        // This answer does not confirm the open note again.
        if related.is_some()
            && let Some(share) = &book.share
        {
            until = until.min(share.until);
        }
        if until <= Instant::now() && !writing {
            return Err(Failure::Page);
        }
        book.share = Some(Share {
            revision: reply.sharing_revision,
            writable: reply.writable,
            until,
        });
        let mut data = book.full_project(action, step, reply.result, review_until)?;
        let Some(full) = book.full.as_ref().filter(|full| full.observation.is_some()) else {
            return Ok(ControlFlow::Break(data));
        };
        if let Some(approval) = full
            .review
            .as_ref()
            .and_then(|row| row.approval(grant.instance.key.instance_id.as_str()))
        {
            self.binding
                .reviews(home, vec![approval])
                .map_err(|_| Failure::Review)?;
        }
        data["writable"] = json!(reply.writable);
        data["valid_ms"] = json!(until.saturating_duration_since(start).as_millis());
        self.notebook = std::mem::take(book);
        Ok(ControlFlow::Break(data))
    }

    /// The host recognizes the same confirmation again, so a person may repeat
    /// it while its review is valid. It is never sent again by itself.
    fn notebook_repeat(
        &mut self,
        book: &mut Notebook,
        home: &Path,
        instance: &str,
    ) -> Option<Value> {
        let proposal = book.repeat()?;
        if let Some(approval) = proposal.approval(instance) {
            self.binding.reviews(home, vec![approval]).ok()?;
        }
        let left = proposal.until.saturating_duration_since(Instant::now());
        let data = json!({"status":"uncertain","full":true,"retry":proposal.handle,
            "valid_ms":left.as_millis(),"writable":true});
        self.notebook = std::mem::take(book);
        Some(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), &'static str>;

    fn row(editable: bool) -> std::result::Result<AssistantNotebook2Row, &'static str> {
        serde_json::from_value(json!({
            "id":"trip","revision":3,"excerpt":"Buy","checklist_total":0,"checklist_done":0,
            "author":"owner","updated_at":"1970-01-01T00:00:10Z","archived":false,"pinned":false,
            "editable":editable,"schedules":0
        }))
        .map_err(|_| "row")
    }

    fn opened(editable: bool) -> std::result::Result<(Notebook, String), &'static str> {
        let mut book = Notebook {
            share: Some(Share {
                revision: NonZeroU64::MIN,
                writable: true,
                until: Instant::now() + LEASE,
            }),
            full: Some(State::default()),
            ..Notebook::default()
        };
        let step = FullStep::Open {
            id: "trip".into(),
            revision: 3,
            protected: !editable,
        };
        let result = FullOutcome::Note {
            note: Box::new(row(editable)?),
            content: serde_json::from_value(json!({"text":"Buy the ticket"}))
                .map_err(|_| "content")?,
            schedules: Vec::new(),
            links: serde_json::from_value(json!([
                {"kind":"memory","target":"00aa","revision":2,"current_revision":3,"state":"needs_review"},
                {"kind":"goal","target":"00bb","revision":2,"state":"current"},
                {"kind":"evidence","state":"withdrawn"},
            ]))
            .map_err(|_| "links")?,
        };
        let action = FullAction::Get { id: "trip".into() };
        let data = book
            .full_project(action, step, result, None)
            .map_err(|_| "open")?;
        let mut links = data["links"].clone();
        for link in links.as_array_mut().ok_or("links")? {
            let handle = link["unlink"].take();
            if handle.as_str().is_some_and(|handle| handle.len() == 64) != editable {
                return Err("unlink");
            }
        }
        let expected = json!([
            {"kind":"memory","revision":"2","unlink":null,"current_revision":"3","state":"needs_review"},
            {"kind":"goal","revision":"2","unlink":null,"current_revision":null,"state":"current"},
            {"kind":"evidence","revision":null,"unlink":null,"current_revision":null,"state":"withdrawn"},
        ]);
        // The opaque target ends here.
        let text = data.to_string();
        if links != expected || text.contains("\"00aa\"") || text.contains("\"00bb\"") {
            return Err("links");
        }
        let handle = data["note"]["handle"].as_str().ok_or("handle")?.to_owned();
        Ok((book, handle))
    }

    /// Preview one edit and return the browser's review handle.
    fn preview(
        book: &mut Notebook,
        note: &str,
        edit: Value,
        schedules: Option<&str>,
    ) -> std::result::Result<String, &'static str> {
        let (action, step) = book
            .full_plan(Op::PreviewFull {
                note: note.into(),
                edit,
                schedules: schedules.map(str::to_owned),
            })
            .map_err(|_| "plan")?;
        let result = FullOutcome::Review {
            review: "ab".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
            schedules: Vec::new(),
        };
        let data = book
            .full_project(action, step, result, Some(Instant::now() + LEASE))
            .map_err(|_| "review")?;
        Ok(data["review"].as_str().ok_or("review handle")?.to_owned())
    }

    #[test]
    fn one_review_applies_only_the_same_edit_once() -> TestResult {
        let pin = json!({"kind":"pin","pinned":true});
        let (mut book, note) = opened(true)?;
        let review = preview(&mut book, &note, pin.clone(), Some("detach"))?;
        let apply = |review: &str, edit: &Value| Op::ApplyFull {
            review: review.into(),
            edit: edit.clone(),
        };
        let other = json!({"kind":"pin","pinned":false});
        assert!(book.full_plan(apply(&review, &other)).is_err());
        // The failed attempt already used up the review.
        assert!(book.full_plan(apply(&review, &pin)).is_err());
        let review = preview(&mut book, &note, pin.clone(), Some("detach"))?;
        assert!(matches!(
            book.full_plan(apply(&review, &pin)),
            Ok((FullAction::Apply { change, .. }, FullStep::Confirm))
                if change.expected == 3 && change.schedules == Some(Choice::Detach)
        ));
        Ok(())
    }

    #[test]
    fn a_deletion_is_only_confirmed_by_the_operation_with_a_device_code() -> TestResult {
        let delete = json!({"kind":"delete"});
        let (mut book, note) = opened(true)?;
        let review = preview(&mut book, &note, delete.clone(), None)?;
        assert!(
            book.full_plan(Op::ApplyFull {
                review,
                edit: delete.clone(),
            })
            .is_err()
        );
        let review = preview(&mut book, &note, delete, None)?;
        assert!(matches!(
            book.full_plan(Op::Delete { review }),
            Ok((FullAction::Apply { change, .. }, _)) if matches!(change.edit, Edit::Delete {})
        ));
        let review = preview(&mut book, &note, json!({"kind":"pin","pinned":true}), None)?;
        assert!(book.full_plan(Op::Delete { review }).is_err());
        Ok(())
    }

    #[test]
    fn protected_notes_and_unknown_fields_never_reach_the_host() -> TestResult {
        let (mut book, note) = opened(false)?;
        assert!(preview(&mut book, &note, json!({"kind":"delete"}), None).is_err());
        assert!(book.reminder(&note).is_err());
        let (mut book, note) = opened(true)?;
        for (edit, schedules) in [
            (json!({"kind":"pin","pinned":true,"owner":"x"}), None),
            (json!({"kind":"delete","force":true}), None),
            (json!({"kind":"pin","pinned":true}), Some("resume")),
        ] {
            assert!(preview(&mut book, &note, edit, schedules).is_err());
        }
        assert!(preview(&mut book, "other", json!({"kind":"delete"}), None).is_err());
        assert!(book.reminder(&note).is_ok());
        Ok(())
    }

    #[test]
    fn a_choice_keeps_the_open_note_but_creates_no_review() -> TestResult {
        let (mut book, note) = opened(true)?;
        let (action, step) = book
            .full_plan(Op::PreviewDelete { note })
            .map_err(|_| "plan")?;
        let result = serde_json::from_value(json!({
            "kind":"choice_required","id":"trip","schedules":[{"id":"one","revision":1,
                "kind":"reminder","status":"scheduled","busy":false}]
        }))
        .map_err(|_| "choice")?;
        let data = book
            .full_project(action, step, result, None)
            .map_err(|_| "project")?;
        assert_eq!(data["status"], "choice");
        assert_eq!(data["schedules"][0]["next_due"], Value::Null);
        assert!(book.full.as_ref().is_some_and(State::settled));
        Ok(())
    }

    #[test]
    fn references_stand_beside_the_open_note() -> TestResult {
        let (mut book, note) = opened(true)?;
        assert!(
            book.full_plan(Op::Related {
                note: "other".into()
            })
            .is_err()
        );
        let (action, step) = book.full_plan(Op::Related { note }).map_err(|_| "plan")?;
        let result = serde_json::from_value(json!({
            "kind":"relations","id":"trip","removed":1,
            "rows":[{"kind":"note","id":"hotel","incoming":true,"state":"current"},
                {"kind":"note","id":"flight","incoming":false,"state":"current"}]
        }))
        .map_err(|_| "relations")?;
        let data = book
            .full_project(action, step, result, None)
            .map_err(|_| "project")?;
        assert_eq!(data["rows"][0]["id"], "hotel");
        assert_eq!(data["removed"], 1);
        assert!(data["rows"][0]["unlink"].is_null() && data["rows"][1]["unlink"].is_string());
        let (_, edit) = book
            .resolve(json!({"kind":"unlink","link":data["unlink_removed"]}))
            .map_err(|_| "removed")?;
        assert!(matches!(
            edit,
            Edit::Unlink {
                link: AssistantNoteLinkRef::Withdrawn { link: None },
                topic: false
            }
        ));
        assert!(book.opened.is_some());
        assert!(book.full.as_ref().is_some_and(State::settled));
        Ok(())
    }

    /// A handle as a page of targets would give it out.
    fn known(book: &mut Notebook, named: Named) -> std::result::Result<String, &'static str> {
        let full = book.full.as_mut().ok_or("full")?;
        full.name(named).map_err(|_| "handle")
    }

    fn hotel() -> Named {
        Named::Target(AssistantNoteTarget::Note { id: "hotel".into() })
    }

    #[test]
    fn only_a_shown_target_can_be_linked_and_never_a_typed_one() -> TestResult {
        let (mut book, note) = opened(true)?;
        for edit in [
            json!({"kind":"link","target":{"kind":"note","id":"hotel"}}),
            json!({"kind":"unlink","link":{"by":"withdrawn"}}),
            json!({"kind":"unlink","link":{"by":"row","link":"memory","target":"00aa00aa00aa00aa"}}),
            json!({"kind":"link","target":"hotel"}),
            json!({"kind":"remember","space":"private","fact":"trip"}),
            json!({"kind":"task","objective":"Book","space":"private"}),
        ] {
            assert!(preview(&mut book, &note, edit, None).is_err());
        }
        let target = known(&mut book, hotel())?;
        let space = known(&mut book, Named::Space("private".into()))?;
        // A handle stands only for what it was given out for.
        for edit in [
            json!({"kind":"link","target":space}),
            json!({"kind":"remember","space":target,"fact":"trip"}),
            json!({"kind":"link","target":target,"topic":space}),
        ] {
            assert!(preview(&mut book, &note, edit, None).is_err());
        }
        let edit = json!({"kind":"link","target":target,"source":true});
        let review = preview(&mut book, &note, edit.clone(), None)?;
        assert!(matches!(
            book.full_plan(Op::ApplyFull { review, edit }),
            Ok((FullAction::Apply { change, .. }, FullStep::Confirm))
                if change.id == "trip" && change.expected == 3 && matches!(
                    &change.edit,
                    Edit::Link { target: AssistantNoteTarget::Note { id }, source: true, topic: false }
                        if id == "hotel"
                )
        ));
        Ok(())
    }

    #[test]
    fn a_link_of_a_topic_changes_that_topic_at_its_shown_revision() -> TestResult {
        let (mut book, note) = opened(true)?;
        let topic = |revision| Named::Topic {
            id: "coast".into(),
            revision,
        };
        let shown = known(&mut book, topic(8))?;
        let newer = known(&mut book, topic(9))?;
        // The open note itself is the target.
        let edit = json!({"kind":"link","target":note,"topic":shown});
        assert!(preview(&mut book, &note, edit.clone(), Some("cancel")).is_err());
        let review = preview(&mut book, &note, edit.clone(), None)?;
        assert!(matches!(
            book.full_plan(Op::ApplyFull { review, edit: edit.clone() }),
            Ok((FullAction::Apply { change, .. }, _))
                if change.id == "coast" && change.expected == 8 && matches!(
                    &change.edit,
                    Edit::Link { target: AssistantNoteTarget::Note { id }, topic: true, .. }
                        if id == "trip"
                )
        ));
        let review = preview(&mut book, &note, edit, None)?;
        let other = json!({"kind":"link","target":note,"topic":newer});
        assert!(
            book.full_plan(Op::ApplyFull {
                review,
                edit: other
            })
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_fact_is_only_saved_by_the_operation_with_a_device_code() -> TestResult {
        let (mut book, note) = opened(true)?;
        let space = known(&mut book, Named::Space("private".into()))?;
        let edit = json!({"kind":"remember","space":space,"fact":"trip"});
        let review = preview(&mut book, &note, edit.clone(), None)?;
        assert!(
            book.full_plan(Op::ApplyFull {
                review,
                edit: edit.clone()
            })
            .is_err()
        );
        let review = preview(&mut book, &note, edit, None)?;
        let approval = book
            .full
            .as_ref()
            .and_then(|full| full.review.as_ref())
            .and_then(|proposal| proposal.approval("main"))
            .ok_or("approval")?;
        assert_eq!(approval.id, review);
        assert_eq!(
            approval.summary,
            "UIA main · Notiz trip Revision 3 als Fakt private/trip speichern"
        );
        assert!(matches!(
            book.full_plan(Op::Remember { review }),
            Ok((FullAction::Apply { change, .. }, FullStep::Confirm)) if matches!(
                &change.edit,
                Edit::Remember { space, fact } if space == "private" && fact == "trip"
            )
        ));
        // No other review becomes a fact, and a task needs no code.
        let task = json!({"kind":"task","objective":"Book"});
        let review = preview(&mut book, &note, task, None)?;
        let full = book.full.as_ref().and_then(|full| full.review.as_ref());
        assert!(full.is_some_and(|proposal| proposal.approval("main").is_none()));
        assert!(book.full_plan(Op::Remember { review }).is_err());
        Ok(())
    }

    #[test]
    fn an_unanswered_link_can_repeat_exactly_the_same_confirmation() -> TestResult {
        let (mut book, note) = opened(true)?;
        let edit = json!({"kind":"task","objective":"Book"});
        let review = preview(&mut book, &note, edit.clone(), None)?;
        let apply = |edit: &Value| Op::ApplyFull {
            review: review.clone(),
            edit: edit.clone(),
        };
        let (first, _) = book.full_plan(apply(&edit)).map_err(|_| "first")?;
        assert!(
            book.repeat()
                .is_some_and(|proposal| proposal.handle == review)
        );
        let (second, _) = book.full_plan(apply(&edit)).map_err(|_| "second")?;
        assert!(stamp(&first).ok() == stamp(&second).ok());
        assert!(book.repeat().is_some());
        let other = json!({"kind":"task","objective":"Pack"});
        assert!(book.full_plan(apply(&other)).is_err());
        assert!(book.repeat().is_none());
        // Every other change stays uncertain without a second try.
        let pin = json!({"kind":"pin","pinned":true});
        let review = preview(&mut book, &note, pin.clone(), None)?;
        assert!(book.full_plan(Op::ApplyFull { review, edit: pin }).is_ok());
        assert!(book.repeat().is_none());
        Ok(())
    }

    #[test]
    fn two_withdrawn_links_of_one_kind_get_no_handle() -> TestResult {
        let links: Vec<AssistantNoteLink> = serde_json::from_value(json!([
            {"kind":"memory","state":"withdrawn"},
            {"kind":"memory","state":"withdrawn"},
            {"kind":"evidence","state":"withdrawn"},
        ]))
        .map_err(|_| "links")?;
        let mut full = State::default();
        let rows = link_rows(&mut full, &links, true).map_err(|_| "rows")?;
        assert!(rows[0]["unlink"].is_null() && rows[1]["unlink"].is_null());
        assert!(rows[2]["unlink"].is_string() && full.named.len() == 1);
        let rows = link_rows(&mut full, &links, false).map_err(|_| "rows")?;
        assert!(rows.iter().all(|row| row["unlink"].is_null()));
        Ok(())
    }

    #[test]
    fn a_refused_call_never_means_a_missing_function() {
        assert!(absent(&SdkError::Rollover(RolloverFailure::Unsupported)));
        assert!(!absent(&SdkError::RemoteCall(Call::AuthorityDenied)));
        assert!(!unknown_read(&SdkError::RemoteCall(Call::AuthorityDenied)));
        assert!(unknown_read(&SdkError::RemoteCall(Call::Protocol)));
        assert!(!absent(&SdkError::Rollover(RolloverFailure::Stale)));
    }
}
