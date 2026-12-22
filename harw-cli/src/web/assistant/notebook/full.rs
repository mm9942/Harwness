//! Complete notes with title, tags, checklist and linked schedules. The
//! session keeps handles, revisions, digests and the host's own review only.
//! The browser repeats the exact edit when it confirms.

use harw_protocol::{
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{ASSISTANT_REMINDER_BYTES, AssistantNoteAuthor},
};
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantLinkedSchedule, AssistantNoteContent, AssistantNoteLink, AssistantNoteRelation,
    AssistantNotebook2Action as FullAction,
    AssistantNotebook2Change as FullChange, AssistantNotebook2Edit as Edit,
    AssistantNotebook2Result as FullOutcome, AssistantNotebook2Row,
    AssistantScheduleChoice as Choice, RemoteConnectStage,
};
use jiff::Timestamp;

use super::*;

/// Request identity, review and frame around one change.
const ENVELOPE_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct State {
    next: Option<(String, FullAction)>,
    /// Always a read and the digest of its observed answer.
    observation: Option<(FullAction, blake3::Hash)>,
    review: Option<Proposal>,
}

impl State {
    /// An observed read without an open proposal.
    pub(super) fn settled(&self) -> bool {
        self.observation.is_some() && self.review.is_none()
    }
}

/// The change without its content, and the host review that covers it.
struct Proposal {
    handle: String,
    id: String,
    expected: u64,
    delete: bool,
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

/// Without the target. It is opaque and of no use to the browser.
fn link_rows(rows: &[AssistantNoteLink]) -> Vec<Value> {
    let text = |revision: Option<u64>| revision.map(|value| value.to_string());
    rows.iter()
        .map(|row| {
            json!({"kind":row.kind,"revision":text(row.revision),
                "current_revision":text(row.current_revision),"state":row.state})
        })
        .collect()
}

fn relation_rows(rows: &[AssistantNoteRelation]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            json!({"kind":row.kind,"id":row.id,"incoming":row.incoming,"state":row.state})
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
        let (note, edit, schedules) = match operation {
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
                parse::<Edit>(edit)?,
                match schedules.as_deref() {
                    None => None,
                    Some("cancel") => Some(Choice::Cancel),
                    Some("detach") => Some(Choice::Detach),
                    Some(_) => return Err(Failure::Invalid),
                },
            ),
            Op::PreviewDelete { note } => (note, Edit::Delete {}, None),
            _ => return Err(Failure::Review),
        };
        let row = self
            .opened
            .as_ref()
            .filter(|row| row.handle == note && !row.protected)
            .ok_or(Failure::Review)?;
        exact(FullChange {
            id: row.id.clone(),
            expected: row.revision,
            edit,
            schedules,
        })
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
                let edit = parse::<Edit>(edit)?;
                // A deletion needs the code of the owner device.
                if matches!(edit, Edit::Delete {}) {
                    return Err(Failure::Review);
                }
                let proposal = proposed.ok_or(Failure::Review)?;
                (proposal.confirm(&review, edit)?, FullStep::Confirm)
            }
            Op::Delete { review } => {
                let proposal = proposed.ok_or(Failure::Review)?;
                (
                    proposal.confirm(&review, Edit::Delete {})?,
                    FullStep::Confirm,
                )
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
            ) => Ok(json!({
                "status":"related","full":true,"id":id,"supported":true,
                "rows":relation_rows(&rows),"removed":removed,"more":more,
            })),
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
                    "links":link_rows(&links),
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

    fn summary(&self, instance: &str) -> String {
        let schedules = match self.schedules {
            Some(_) if self.affected == 0 => String::new(),
            Some(Choice::Cancel) => format!(" · {} Termine beenden", self.affected),
            Some(Choice::Detach) => {
                format!(" · {} Termine mit geprüftem Text behalten", self.affected)
            }
            None => String::new(),
        };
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
        let first = match &operation {
            Op::List { query, archived } => Some((query.clone(), *archived)),
            Op::PreviewFullCreate { .. } | Op::PreviewFull { .. } | Op::ApplyFull { .. } => None,
            Op::Scheduled {} | Op::Suggest { .. } | Op::ConfirmSuggestion { .. } => {
                return Ok(ControlFlow::Continue(operation));
            }
            _ if book.full.is_some() => None,
            _ => return Ok(ControlFlow::Continue(operation)),
        };
        let deletion = match &operation {
            Op::Delete { review } => Some(review.clone()),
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
        if let Some(review) = deletion {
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
                let reason = Failure::from(error);
                if matches!(reason, Failure::Denied | Failure::Unsupported) {
                    self.refresh_permissions().await?;
                }
                if writing {
                    return Ok(ControlFlow::Break(json!({"status":"uncertain"})));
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
        if let Some(proposal) = full.review.as_ref().filter(|row| row.delete) {
            let approval = pairing::Review {
                id: proposal.handle.clone(),
                summary: proposal.summary(grant.instance.key.instance_id.as_str()),
            };
            self.binding
                .reviews(home, vec![approval])
                .map_err(|_| Failure::Review)?;
        }
        data["writable"] = json!(reply.writable);
        data["valid_ms"] = json!(until.saturating_duration_since(start).as_millis());
        self.notebook = std::mem::take(book);
        Ok(ControlFlow::Break(data))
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
        let links = [
            json!({"kind":"memory","revision":"2","current_revision":"3","state":"needs_review"}),
            json!({"kind":"goal","revision":"2","current_revision":null,"state":"current"}),
            json!({"kind":"evidence","revision":null,"current_revision":null,"state":"withdrawn"}),
        ];
        // The opaque target ends here.
        if data["links"] != json!(links) {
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
        let (action, step) = book
            .full_plan(Op::Related { note })
            .map_err(|_| "plan")?;
        let result = serde_json::from_value(json!({
            "kind":"relations","id":"trip","removed":1,
            "rows":[{"kind":"note","id":"hotel","incoming":true,"state":"current"}]
        }))
        .map_err(|_| "relations")?;
        let data = book
            .full_project(action, step, result, None)
            .map_err(|_| "project")?;
        assert_eq!(data["rows"][0]["id"], "hotel");
        assert_eq!(data["removed"], 1);
        assert!(book.opened.is_some());
        assert!(book.full.as_ref().is_some_and(State::settled));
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
