//! Keeping one message of the main conversation as a fact, the texts that wait
//! and the undo. The browser only sees random handles. Message and entry IDs,
//! revisions and the release stay in this bridge. A change is previewed first
//! and sent once. Saving and undoing need a fresh code from the enrolled
//! device. Without an answer the outcome is uncertain, and only exactly the
//! same request can be prepared again.

use std::{
    num::NonZeroU64,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use harw_protocol::uia::AssistantInstanceKey;
use harw_tui::hosted::{
    HostedConnector as _,
    personal::slots::remember::{
        Evidence, Field, Form, Kind, Made, Obstacle, entry_form, evidence, last_day, made_from,
        standing,
    },
};
use harw_types::ItemId;
use harwness_sdk::{
    AssistantFactSuggestion, AssistantMemoryAction as Call,
    AssistantMemoryCandidateAction as Change, AssistantMemoryCandidateDraft as Draft,
    AssistantMemoryCandidateOrigin as Origin, AssistantMemoryCandidateReceipt as Receipt,
    AssistantMemoryCandidateResult as View, AssistantMemoryCandidateRow as Row,
    AssistantMemoryCandidateSource as Source, AssistantMemoryCandidateTarget as Target,
    AssistantMemoryReply as Reply, AssistantMemoryRequest as Request,
    AssistantMemoryResult as Outcome, AssistantSensitivity as Sensitivity,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing, token,
};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |operation| operation["op"] == "apply",
    run,
};

const LEASE: Duration = Duration::from_secs(90);
/// The oldest handle goes first. A page never shows as many.
const MAX_ITEMS: usize = 128;

/// Belongs to one selection. Only a request without an answer outlives it.
#[derive(Default)]
pub(in super::super) struct State {
    /// The host does not offer this function to this device.
    absent: bool,
    known: Option<Known>,
    items: Vec<Item>,
    proposal: Option<Proposal>,
    open: Option<Open>,
}

/// From the last answer of the host.
#[derive(Clone, Copy, Eq, PartialEq)]
struct Known {
    grant: NonZeroU64,
    sharing: NonZeroU64,
}

/// What a random name of the page stands for.
struct Item {
    handle: String,
    thing: Thing,
}

#[derive(Clone)]
enum Thing {
    /// A message or a waiting text as the page shows it.
    Draft(Box<Form>),
    Saved(Receipt),
}

/// One change on display. It is sent at most once.
struct Proposal {
    handle: String,
    kind: Kind,
    change: Change,
    known: Known,
    /// The draft again, to return to after a conflict.
    form: Option<Box<Form>>,
    until: Instant,
}

/// The last sent change without an answer.
struct Open {
    instance: AssistantInstanceKey,
    known: Known,
    kind: Kind,
    change: Change,
    form: Option<Box<Form>>,
}

impl State {
    pub(in super::super) fn retire(&mut self) {
        let open = self.open.take();
        *self = Self {
            open,
            ..Self::default()
        };
    }

    /// A new grant or release ends every name of the former one.
    fn learn(&mut self, known: Known) {
        if self.known != Some(known) {
            self.items.clear();
            self.proposal = None;
        }
        self.known = Some(known);
    }

    fn hide(&mut self) {
        self.absent = true;
        self.known = None;
        self.items.clear();
        self.proposal = None;
    }

    fn name(&mut self, thing: Thing) -> Result<String> {
        if self.items.len() >= MAX_ITEMS {
            self.items.remove(0);
        }
        let handle = token()?;
        self.items.push(Item {
            handle: handle.clone(),
            thing,
        });
        Ok(handle)
    }

    fn find(&self, handle: &str) -> Option<Thing> {
        self.items
            .iter()
            .find(|item| item.handle == handle)
            .map(|item| item.thing.clone())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Step {
    Save,
    Later,
    Dismiss,
    Undo,
}

impl From<Step> for Kind {
    fn from(step: Step) -> Self {
        match step {
            Step::Save => Self::Save,
            Step::Later => Self::Later,
            Step::Dismiss => Self::Dismiss,
            Step::Undo => Self::Undo,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List {
        offset: Option<u16>,
    },
    /// `head` and `message` name what the browser shows. The bridge reads the
    /// text again itself.
    Start {
        head: String,
        message: String,
    },
    /// What became of a sent `/remember`.
    Look {
        message: String,
    },
    Preview {
        kind: Step,
        item: String,
        fact: Option<String>,
        text: Option<String>,
        sensitivity: Option<Sensitivity>,
        /// Last day as YYYY-MM-DD.
        until: Option<String>,
    },
    /// Saves or undoes. Only this needs the code of the enrolled device.
    Apply {
        review: String,
    },
    /// Keeps for later or discards.
    Store {
        review: String,
    },
    /// Prepares the request without an answer once more, unchanged.
    Again {},
}

/// Whether the device may save is reported only in the answer. A named thread
/// never offers this function.
fn available(session: &Session) -> bool {
    !session.remember.absent
        && session.binding.context.is_none()
        && session.chat.thread().is_none()
        && session.permissions.as_ref().is_some_and(|grant| {
            [
                Capability::Discover,
                Capability::ReadConversation,
                Capability::SendMessage,
            ]
            .iter()
            .all(|right| grant.capabilities.contains(right))
        })
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(handle(session, home, access, operation))
}

async fn handle(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    operation: Value,
) -> Result<Value> {
    // Any further step ends an earlier preview, even an unreadable one.
    let proposal = session.remember.proposal.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    match operation {
        Operation::List { offset } => list(session, home, offset.unwrap_or_default()).await,
        Operation::Start { head, message } => start(session, home, &head, &message).await,
        Operation::Look { message } => look(session, home, &message).await,
        Operation::Preview {
            kind,
            item,
            fact,
            text,
            sensitivity,
            until,
        } => {
            let edits = Edits::new(kind, fact, text, sensitivity, until)?;
            preview(session, home, kind.into(), &item, edits)
        }
        Operation::Apply { review } => {
            let proposal = chosen(proposal, &review, true)?;
            apply(session, home, access, proposal).await
        }
        Operation::Store { review } => {
            let proposal = chosen(proposal, &review, false)?;
            if !binds(session, &proposal) {
                return Ok(status("changed"));
            }
            send(session, home, proposal).await
        }
        Operation::Again {} => again(session, home).await,
    }
}

/// Saving a fact and deleting one are confirmed on the enrolled device.
const fn guarded(kind: Kind) -> bool {
    matches!(kind, Kind::Save | Kind::Undo)
}

/// Neither way accepts a proposal that belongs to the other one.
fn chosen(proposal: Option<Proposal>, review: &str, guard: bool) -> Result<Proposal> {
    let proposal = proposal
        .filter(|proposal| proposal.handle == review)
        .ok_or(Failure::Review)?;
    if guarded(proposal.kind) != guard {
        return Err(Failure::Invalid);
    }
    Ok(proposal)
}

/// The complete draft of the page. A removal has none.
struct Edits {
    fact: String,
    text: String,
    sensitivity: Sensitivity,
    until: String,
}

impl Edits {
    fn new(
        kind: Step,
        fact: Option<String>,
        text: Option<String>,
        sensitivity: Option<Sensitivity>,
        until: Option<String>,
    ) -> Result<Option<Self>> {
        match (kind, fact, text, sensitivity, until) {
            (Step::Save | Step::Later, Some(fact), Some(text), Some(sensitivity), until) => {
                Ok(Some(Self {
                    fact,
                    text,
                    sensitivity,
                    until: until.unwrap_or_default(),
                }))
            }
            (Step::Dismiss | Step::Undo, None, None, None, None) => Ok(None),
            _ => Err(Failure::Invalid),
        }
    }

    /// The error names the part that has to be corrected.
    fn apply(&self, form: &Form, now: Timestamp) -> std::result::Result<Form, &'static str> {
        let mut next = form.with(Field::Name, &self.fact, now).ok_or("name")?;
        next = next.with(Field::Text, &self.text, now).ok_or("text")?;
        next = next.with(Field::End, &self.until, now).ok_or("day")?;
        next.draft.sensitivity = self.sensitivity;
        Ok(next)
    }
}

enum Answer {
    Reply(Box<Reply>, Instant),
    /// A final display without any further step.
    Status(Value),
}

fn status(name: &str) -> Value {
    json!({"status":name})
}

fn grant_revision(session: &Session) -> Result<NonZeroU64> {
    session
        .permissions
        .as_ref()
        .map(|grant| grant.grant_revision)
        .ok_or(Failure::Unsupported)
}

fn current(session: &Session, home: &Path, until: Instant) -> bool {
    session.source.verify().is_ok()
        && session.binding.current(home)
        && session
            .grant_until
            .is_some_and(|until| until > Instant::now())
        && session.expires > Instant::now()
        && until > Instant::now()
}

fn lease(session: &Session, start: Instant) -> Result<Instant> {
    Ok(session
        .expires
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE))
}

/// One exchange. After a sent change every failure is uncertain. `not_sent`
/// means that nothing has left this bridge.
async fn exchange(
    session: &mut Session,
    home: &Path,
    action: Change,
    sharing: Option<NonZeroU64>,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let writing = action.writes();
    let view = session.selection.presentation().ok_or(Failure::Changed)?;
    let request = Request {
        instance: view.instance.clone(),
        definition: view.definition.clone(),
        config_revision: view.config_revision,
        grant_revision: grant,
        sharing_revision: sharing,
        action: Call::Candidates { action },
    };
    request.validate().map_err(|_| Failure::Invalid)?;
    let start = Instant::now();
    let lease = lease(session, start)?;
    let until = limit.map_or(lease, |limit| limit.min(lease));
    // The last local check comes directly before the only request.
    let sent = AtomicBool::new(false);
    let result = session
        .client
        .memory_if_current(
            &session.selection,
            grant,
            sharing,
            request.action.clone(),
            || {
                let current = current(session, home, until);
                sent.store(current, Ordering::Relaxed);
                current
            },
        )
        .await;
    let (reply, known) = match result.map_err(Failure::from) {
        Ok(answer) => answer,
        Err(_) if writing => {
            let name = if sent.load(Ordering::Relaxed) {
                "uncertain"
            } else {
                "not_sent"
            };
            return Ok(Answer::Status(status(name)));
        }
        Err(failure @ (Failure::Denied | Failure::Unsupported | Failure::Invalid)) => {
            // A withdrawn grant still ends the login here.
            session.refresh_permissions().await?;
            // An older host refuses the first list just like a missing right.
            if session.remember.known.is_none()
                && !matches!(failure, Failure::Invalid)
                && grant_revision(session)? == grant
            {
                session.remember.hide();
                return Ok(Answer::Status(status("unsupported")));
            }
            session.remember.known = None;
            return Ok(Answer::Status(status("unavailable")));
        }
        Err(Failure::Busy | Failure::Offline) => {
            return Ok(Answer::Status(status("unavailable")));
        }
        Err(failure) => return Err(failure),
    };
    if reply.grant_revision != grant || reply.validate_for(&request).is_err() {
        return Ok(Answer::Status(status(if writing {
            "uncertain"
        } else {
            "changed"
        })));
    }
    if !known || !reply.access.save {
        session.remember.hide();
        // A stored change stays true, also if the right ended right after it.
        if !writing {
            return Ok(Answer::Status(status("unsupported")));
        }
    } else {
        session.remember.learn(Known {
            grant,
            sharing: reply.sharing_revision,
        });
    }
    Ok(Answer::Reply(Box::new(reply), start))
}

/// End of the answer on this device.
fn deadline(session: &Session, reply: &Reply, start: Instant) -> Result<Instant> {
    // A late answer closes this page only, never the login.
    let until = grant_deadline(start, reply.checked_at, reply.expires_at)
        .map_err(|_| Failure::Page)?
        .min(lease(session, start)?);
    if until <= Instant::now() {
        return Err(Failure::Page);
    }
    Ok(until)
}

fn millis(until: Instant) -> u128 {
    until.saturating_duration_since(Instant::now()).as_millis()
}

/// One page of the list with its end, or a final display.
async fn read(
    session: &mut Session,
    home: &Path,
    offset: u16,
) -> Result<std::result::Result<(View, Instant), Value>> {
    let sharing = match (offset, session.remember.known) {
        // The first page also learns the current release.
        (0, _) => None,
        (_, Some(known)) => Some(known.sharing),
        (_, None) => return Ok(Err(status("changed"))),
    };
    let (reply, start) =
        match exchange(session, home, Change::List { offset }, sharing, None).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Status(status) => return Ok(Err(status)),
        };
    let until = deadline(session, &reply, start)?;
    match reply.result {
        Outcome::Candidates { result } => Ok(Ok((*result, until))),
        _ => Err(Failure::Page),
    }
}

/// Whether a sent change of the selected assistant still has no answer.
fn unsettled(session: &Session) -> Option<&Open> {
    let view = session.selection.presentation()?;
    session
        .remember
        .open
        .as_ref()
        .filter(|open| open.instance == view.instance.key)
}

const fn word(kind: Kind) -> &'static str {
    match kind {
        Kind::Save => "save",
        Kind::Later => "later",
        Kind::Dismiss => "dismiss",
        Kind::Undo => "undo",
    }
}

const fn obstacle_word(obstacle: Obstacle) -> &'static str {
    match obstacle {
        Obstacle::Excluded => "excluded",
        Obstacle::Off => "off",
        Obstacle::NoTarget => "no_target",
        Obstacle::Offline => "offline",
        Obstacle::NoRight => "no_right",
        Obstacle::Instruction => "instruction",
        Obstacle::Ended | Obstacle::Invalid => "invalid",
    }
}

async fn list(session: &mut Session, home: &Path, offset: u16) -> Result<Value> {
    let (view, until) = match read(session, home, offset).await? {
        Ok(page) => page,
        Err(status) => return Ok(status),
    };
    let open = unsettled(session).map(|open| word(open.kind));
    let mut data = show_list(&mut session.remember, &view)?;
    data["status"] = json!("list");
    data["valid_ms"] = json!(millis(until));
    data["unsettled"] = json!(open);
    Ok(data)
}

async fn start(session: &mut Session, home: &Path, head: &str, message: &str) -> Result<Value> {
    let grant = grant_revision(session)?;
    let limit = lease(session, Instant::now())?;
    if !current(session, home, limit) {
        return Err(Failure::Expired);
    }
    let page = session
        .chat
        .displayed_page(&session.client, &session.selection, head, message, || {
            current(session, home, limit)
        })
        .await?;
    let shown = page
        .messages
        .iter()
        .find(|row| row.id.as_str() == message)
        .ok_or(Failure::Invalid)?;
    // The first part of a long message never counts as its whole text.
    if shown.truncated {
        return Ok(status("too_long"));
    }
    let mut presentation = session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .clone();
    // The presentation names only the read rights.
    presentation.capabilities.clone_from(
        &session
            .permissions
            .as_ref()
            .filter(|reply| reply.grant_revision == grant)
            .ok_or(Failure::Changed)?
            .capabilities,
    );
    let Ok(fact) = AssistantFactSuggestion::from_visible(&presentation, &page, message) else {
        return Ok(status("too_long"));
    };
    let (view, until) = match read(session, home, 0).await? {
        Ok(page) => page,
        Err(status) => return Ok(status),
    };
    let form = match made_from(&ItemId(message.to_owned()), &view) {
        Some(Made::Saved(saved)) => {
            return Ok(json!({
                "status":"saved", "valid_ms":millis(until), "before":true, "found":false,
                "receipt":show_receipt(&mut session.remember, saved)?,
            }));
        }
        Some(Made::Waiting(row)) => entry_form(&view, row),
        None => suggested(&fact, &view),
    };
    let form = show_form(&mut session.remember, form)?;
    Ok(json!({
        "status":"form", "valid_ms":millis(until), "message":message, "form":form,
    }))
}

fn suggested(fact: &AssistantFactSuggestion, view: &View) -> Form {
    Form {
        source: fact.source(),
        expected: 0,
        draft: Draft {
            fact: fact.name().to_owned(),
            text: fact.text().to_owned(),
            sensitivity: Sensitivity::Unspecified,
            valid_until: None,
        },
        original: fact.text().to_owned(),
        reason: None,
        target: view.target.clone(),
        remembers: view.remembers,
    }
}

/// What the list shows about one sent message. A failure here never disturbs
/// the conversation and proves nothing.
async fn look(session: &mut Session, home: &Path, message: &str) -> Result<Value> {
    let item = ItemId::try_from_str(message).map_err(|_| Failure::Invalid)?;
    let (view, until) = match read(session, home, 0).await {
        Ok(Ok(page)) => page,
        Ok(Err(mut status)) => {
            status["message"] = json!(message);
            return Ok(status);
        }
        Err(_) => return Ok(json!({"status":"unavailable", "message":message})),
    };
    let mut data = match made_from(&item, &view) {
        Some(Made::Saved(saved)) => json!({
            "status":"saved", "before":false, "found":false,
            "receipt":show_receipt(&mut session.remember, saved)?,
        }),
        Some(Made::Waiting(row)) => json!({
            "status":"waiting", "found":false,
            "row":show_row(&mut session.remember, &view, row)?,
        }),
        None => json!({"status":"none", "obstacle":standing(&view).map(obstacle_word)}),
    };
    data["valid_ms"] = json!(millis(until));
    data["message"] = json!(message);
    Ok(data)
}

/// Nothing is sent here. The change names exactly what the page has shown, so
/// the host refuses it if anything has changed since.
fn preview(
    session: &mut Session,
    home: &Path,
    kind: Kind,
    item: &str,
    edits: Option<Edits>,
) -> Result<Value> {
    let grant = grant_revision(session)?;
    let known = session.remember.known.filter(|known| known.grant == grant);
    let (Some(known), Some(thing)) = (known, session.remember.find(item)) else {
        return Ok(status("changed"));
    };
    let now = Timestamp::now();
    let (change, form) = match propose(kind, thing, edits.as_ref(), now)? {
        Ok(proposed) => proposed,
        Err(refused) => return Ok(refused),
    };
    offer(session, home, kind, change, known, form)
}

type Proposed = (Change, Option<Box<Form>>);

/// The exact change for one item, or a display that names what is missing.
fn propose(
    kind: Kind,
    thing: Thing,
    edits: Option<&Edits>,
    now: Timestamp,
) -> Result<std::result::Result<Proposed, Value>> {
    match (kind, thing, edits) {
        (Kind::Save | Kind::Later, Thing::Draft(form), Some(edits)) => {
            let form = match edits.apply(&form, now) {
                Ok(form) => form,
                Err(cause) => return Ok(Err(json!({"status":"invalid", "cause":cause}))),
            };
            let change = match kind {
                Kind::Save => form.save(now),
                _ => form.later(now),
            };
            Ok(match change {
                Ok(change) => Ok((change, Some(Box::new(form)))),
                Err(Obstacle::Ended) => Err(json!({"status":"invalid", "cause":"day"})),
                Err(Obstacle::Invalid) => Err(json!({"status":"invalid", "cause":"text"})),
                Err(obstacle) => Err(status(obstacle_word(obstacle))),
            })
        }
        (Kind::Dismiss, Thing::Draft(form), None) => {
            let change = removal(&form).ok_or(Failure::Invalid)?;
            Ok(Ok((change, Some(form))))
        }
        (Kind::Undo, Thing::Saved(saved), None) if saved.undo => Ok(Ok((
            Change::Undo {
                id: saved.id,
                expected: saved.revision,
            },
            None,
        ))),
        _ => Err(Failure::Invalid),
    }
}

/// Only a waiting text can be discarded.
fn removal(form: &Form) -> Option<Change> {
    match form.source {
        Source::Candidate { id } => Some(Change::Dismiss {
            id,
            expected: form.expected,
        }),
        Source::Message { .. } => None,
    }
}

/// Keeps the proposal and shows it, for a guarded one also on the enrolled
/// device, which gives the code for it.
fn offer(
    session: &mut Session,
    home: &Path,
    kind: Kind,
    change: Change,
    known: Known,
    form: Option<Box<Form>>,
) -> Result<Value> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    let instance = label.instance.key.instance_id.as_str();
    let handle = token()?;
    let saved = session
        .remember
        .items
        .iter()
        .find_map(|item| match (&item.thing, &change) {
            (Thing::Saved(saved), Change::Undo { id, .. }) if saved.id == *id => Some(saved),
            _ => None,
        });
    let shown = Shown::new(&change, form.as_deref(), saved);
    if guarded(kind) {
        session
            .binding
            .reviews(
                home,
                vec![pairing::Review {
                    id: handle.clone(),
                    summary: shown.summary(instance, kind, &handle),
                }],
            )
            .map_err(|()| Failure::Review)?;
    }
    let until = lease(session, Instant::now())?;
    let mut data = shown.value();
    data["status"] = json!("review");
    data["valid_ms"] = json!(millis(until));
    data["review"] = json!(handle);
    data["kind"] = json!(word(kind));
    session.remember.proposal = Some(Proposal {
        handle,
        kind,
        change,
        known,
        form,
        until,
    });
    Ok(data)
}

/// What a confirmation shows. A missing part is unknown.
struct Shown<'a> {
    draft: Option<&'a Draft>,
    fact: Option<&'a str>,
    space: Option<&'a str>,
    shared: Option<bool>,
}

impl<'a> Shown<'a> {
    fn new(change: &'a Change, form: Option<&'a Form>, saved: Option<&'a Receipt>) -> Self {
        let target = form.and_then(|form| form.target.as_ref());
        match change {
            Change::Remember { space, draft, .. } => Self {
                draft: Some(draft),
                fact: Some(&draft.fact),
                space: Some(space),
                shared: target
                    .filter(|target| target.space == *space)
                    .map(|target| target.shared),
            },
            Change::Keep { draft, .. } => Self {
                draft: Some(draft),
                fact: Some(&draft.fact),
                space: None,
                shared: None,
            },
            _ => Self {
                draft: form.map(|form| &form.draft),
                fact: form
                    .map(|form| form.draft.fact.as_str())
                    .or_else(|| saved.map(|saved| saved.fact.as_str())),
                space: saved.map(|saved| saved.space.as_str()),
                shared: None,
            },
        }
    }

    fn value(&self) -> Value {
        json!({
            "fact":self.fact, "space":self.space, "shared":self.shared,
            "text":self.draft.map(|draft| &draft.text),
            "sensitivity":self.draft.map(|draft| draft.sensitivity),
            "until":self.draft.and_then(|draft| draft.valid_until).map(last_day),
            "ends_at":self.draft
                .and_then(|draft| draft.valid_until)
                .map(|end| end.to_string()),
        })
    }

    /// The whole effect, so that the enrolled device never confirms a browser
    /// that shows something else.
    fn summary(&self, instance: &str, kind: Kind, handle: &str) -> String {
        let effect = match kind {
            Kind::Save => "Merken",
            Kind::Later => "Für später aufheben",
            Kind::Dismiss => "Verwerfen",
            Kind::Undo => "Gemerktes wieder löschen",
        };
        let mut text = format!(
            "UIA {instance} · {effect} · Gedächtnisbereich {} · Name {}",
            self.space.unwrap_or("unbekannt"),
            self.fact.unwrap_or("unbekannt")
        );
        if let Some(draft) = self.draft {
            let sensitivity = match draft.sensitivity {
                Sensitivity::Unspecified => "ohne Angabe",
                Sensitivity::Normal => "normal",
                Sensitivity::Sensitive => "vertraulich",
            };
            let end = draft
                .valid_until
                .map_or_else(|| "kein Ende".to_owned(), |end| format!("bis {end}"));
            text.push_str(&format!(
                " · Schutzbedarf {sensitivity} · {end} · Text: {}",
                draft.text
            ));
        }
        text.push_str(&format!(" · Prüfsumme {handle}"));
        text
    }
}

fn binds(session: &Session, proposal: &Proposal) -> bool {
    session.remember.known == Some(proposal.known)
        && grant_revision(session).is_ok_and(|grant| grant == proposal.known.grant)
        && proposal.until > Instant::now()
}

async fn apply(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    proposal: Proposal,
) -> Result<Value> {
    // An open message must be settled before a change.
    if session.chat.pending() {
        return Err(Failure::Unknown);
    }
    // A wrong request must not use up the code.
    if !binds(session, &proposal) {
        return Ok(status("changed"));
    }
    let code = access.code.as_deref().ok_or(Failure::Review)?;
    if session
        .binding
        .authorize(home, &proposal.handle, code)
        .is_err()
    {
        // Nothing was sent. A mistyped code may be corrected.
        session.remember.proposal = Some(proposal);
        return Err(Failure::Review);
    }
    send(session, home, proposal).await
}

/// Sends the change once. What follows only explains the outcome.
async fn send(session: &mut Session, home: &Path, proposal: Proposal) -> Result<Value> {
    let Proposal {
        kind,
        change,
        known,
        form,
        until,
        ..
    } = proposal;
    let instance = session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .instance
        .key
        .clone();
    let earlier = session.remember.open.replace(Open {
        instance,
        known,
        kind,
        change: change.clone(),
        form: form.clone(),
    });
    let answer = exchange(
        session,
        home,
        change.clone(),
        Some(known.sharing),
        Some(until),
    )
    .await;
    let result = match answer {
        Ok(Answer::Reply(reply, _)) => reply.result,
        Ok(Answer::Status(answer)) if answer["status"] == "not_sent" => {
            session.remember.open = earlier;
            return Ok(answer);
        }
        Ok(Answer::Status(_)) => return Ok(uncertain(session, home, kind, &change).await),
        Err(failure) => {
            // Only a check before the request ends here, so nothing was sent.
            session.remember.open = earlier;
            return Err(failure);
        }
    };
    match result {
        Outcome::Changed { replay, .. } => {
            session.remember.open = earlier.filter(|open| open.change != change);
            Ok(changed(session, home, kind, &change, replay).await)
        }
        Outcome::Conflict { current_revision } => {
            session.remember.open = earlier.filter(|open| open.change != change);
            Ok(conflict(session, home, kind, current_revision, form).await)
        }
        // An unexpected answer to a sent change proves nothing.
        _ => Ok(uncertain(session, home, kind, &change).await),
    }
}

/// The host has confirmed the change. The list only adds the undo.
async fn changed(
    session: &mut Session,
    home: &Path,
    kind: Kind,
    change: &Change,
    replay: bool,
) -> Value {
    let page = match read(session, home, 0).await {
        Ok(Ok(page)) => Some(page),
        _ => None,
    };
    let mut data = match (kind, change) {
        (Kind::Save, Change::Remember { space, draft, .. }) => {
            let receipt = page.as_ref().and_then(|(view, _)| {
                let Evidence::Saved(saved) = evidence(change, view)? else {
                    return None;
                };
                show_receipt(&mut session.remember, saved).ok()
            });
            // Without the list it is unknown whether an undo is possible.
            let receipt = receipt.unwrap_or_else(|| {
                json!({
                    "item":null, "fact":draft.fact, "space":space, "automatic":false,
                    "at":null, "undo":false,
                })
            });
            json!({"status":"saved", "before":replay, "found":false, "receipt":receipt})
        }
        (Kind::Later, _) => json!({"status":"waiting", "found":false, "row":null}),
        (Kind::Dismiss, _) => status("dismissed"),
        _ => status("undone"),
    };
    data["valid_ms"] = json!(remaining(session, page.map(|(_, until)| until)));
    data
}

/// Nothing was changed. The draft returns with the new target, so that it can
/// be checked and confirmed again.
async fn conflict(
    session: &mut Session,
    home: &Path,
    kind: Kind,
    revision: Option<u64>,
    form: Option<Box<Form>>,
) -> Value {
    let page = match read(session, home, 0).await {
        Ok(Ok(page)) => Some(page),
        _ => None,
    };
    let form = page
        .as_ref()
        .zip(form)
        .filter(|_| matches!(kind, Kind::Save | Kind::Later))
        .and_then(|((view, _), form)| renewed(view, *form))
        .and_then(|form| show_form(&mut session.remember, form).ok());
    json!({
        "status":"conflict", "kind":word(kind), "cause":cause(kind, revision),
        "form":form, "valid_ms":remaining(session, page.map(|(_, until)| until)),
    })
}

const fn cause(kind: Kind, revision: Option<u64>) -> &'static str {
    match (kind, revision) {
        (Kind::Save, Some(_)) => "name_taken",
        (Kind::Save, None) => "target_changed",
        (_, Some(_)) => "entry_changed",
        (_, None) => "gone",
    }
}

/// The owner's draft for the target and the entry as they are now. A waiting
/// text that is gone cannot be written again.
fn renewed(view: &View, form: Form) -> Option<Form> {
    let row = match &form.source {
        Source::Candidate { id } => Some(view.rows.iter().find(|row| row.id == *id)?),
        Source::Message { item, .. } => match made_from(item, view) {
            Some(Made::Waiting(row)) => Some(row),
            Some(Made::Saved(_)) => return None,
            None => None,
        },
    };
    let mut next = match row {
        Some(row) => entry_form(view, row),
        None => Form {
            target: view.target.clone(),
            remembers: view.remembers,
            ..form.clone()
        },
    };
    next.draft = form.draft;
    Some(next)
}

/// The change may have had its effect. Only the list can prove that it did.
async fn uncertain(session: &mut Session, home: &Path, kind: Kind, change: &Change) -> Value {
    let page = match read(session, home, 0).await {
        Ok(Ok(page)) => Some(page),
        _ => None,
    };
    if let Some((view, until)) = &page
        && let Some(found) = evidence(change, view)
        && let Ok(mut data) = show_evidence(&mut session.remember, &found)
    {
        session.remember.open = None;
        data["valid_ms"] = json!(millis(*until));
        return data;
    }
    let again = unsettled(session).is_some_and(|open| session.remember.known == Some(open.known));
    json!({
        "status":"uncertain", "kind":word(kind), "again":again,
        "valid_ms":remaining(session, page.map(|(_, until)| until)),
    })
}

fn show_evidence(state: &mut State, found: &Evidence<'_>) -> Result<Value> {
    Ok(match found {
        Evidence::Saved(saved) => json!({
            "status":"saved", "before":false, "found":true,
            "receipt":show_receipt(state, saved)?,
        }),
        Evidence::Waiting => json!({"status":"waiting", "found":true, "row":null}),
    })
}

/// An outcome stays readable even if the list could not be read.
fn remaining(session: &Session, until: Option<Instant>) -> u128 {
    let now = Instant::now();
    millis(until.or_else(|| lease(session, now).ok()).unwrap_or(now))
}

/// Only the owner starts this. It offers the stored request without any
/// difference, or gives it up.
async fn again(session: &mut Session, home: &Path) -> Result<Value> {
    if unsettled(session).is_none() {
        return Ok(status("settled"));
    }
    let (view, until) = match read(session, home, 0).await? {
        Ok(page) => page,
        Err(status) => return Ok(status),
    };
    let Some(open) = unsettled(session) else {
        return Ok(status("settled"));
    };
    let (kind, change, known) = (open.kind, open.change.clone(), open.known);
    let form = open.form.clone();
    if let Some(found) = evidence(&change, &view) {
        let mut data = show_evidence(&mut session.remember, &found)?;
        session.remember.open = None;
        data["valid_ms"] = json!(millis(until));
        return Ok(data);
    }
    // Under another grant or release it would be a new request.
    if session.remember.known != Some(known) {
        session.remember.open = None;
        return Ok(status("no_repeat"));
    }
    for saved in &view.saved {
        if matches!(&change, Change::Undo { id, .. } if saved.id == *id) {
            session.remember.name(Thing::Saved(saved.clone()))?;
        }
    }
    offer(session, home, kind, change, known, form)
}

fn show_list(state: &mut State, view: &View) -> Result<Value> {
    let mut rows = Vec::with_capacity(view.rows.len());
    for row in &view.rows {
        rows.push(show_row(state, view, row)?);
    }
    let mut saved = Vec::with_capacity(view.saved.len());
    for row in &view.saved {
        saved.push(show_receipt(state, row)?);
    }
    Ok(json!({
        "obstacle":standing(view).map(obstacle_word),
        "target":show_target(view.target.as_ref()),
        "rows":rows, "next_offset":view.next_offset, "saved":saved,
    }))
}

fn show_target(target: Option<&Target>) -> Value {
    json!(target.map(|target| json!({"space":target.space, "shared":target.shared})))
}

fn show_row(state: &mut State, view: &View, row: &Row) -> Result<Value> {
    let mut data = show_form(state, entry_form(view, row))?;
    data["origin"] = json!(match &row.origin {
        Origin::Message { role, .. } => json!(role),
        Origin::LookBack => json!("look_back"),
    });
    data["kept_for"] = json!(row.space);
    data["waits_until"] = json!(row.expires_at.to_string());
    Ok(data)
}

/// `waiting` says whether the text can be discarded.
fn show_form(state: &mut State, form: Form) -> Result<Value> {
    let waiting = removal(&form).is_some();
    let obstacle = match form.save(Timestamp::now()) {
        Ok(_) => None,
        Err(obstacle) => Some(obstacle_word(obstacle)),
    };
    let mut data = json!({
        "fact":form.draft.fact, "text":form.draft.text, "sensitivity":form.draft.sensitivity,
        "until":form.draft.valid_until.map(last_day), "reason":form.reason,
        "target":show_target(form.target.as_ref()), "obstacle":obstacle, "waiting":waiting,
    });
    data["item"] = json!(state.name(Thing::Draft(Box::new(form)))?);
    Ok(data)
}

fn show_receipt(state: &mut State, saved: &Receipt) -> Result<Value> {
    let item = state.name(Thing::Saved(saved.clone()))?;
    Ok(json!({
        "item":item, "fact":saved.fact, "space":saved.space, "automatic":saved.automatic,
        "at":saved.at.to_string(), "undo":saved.undo,
    }))
}

#[cfg(test)]
mod tests {
    use harw_types::ContentDigest;
    use harwness_sdk::{
        AssistantHistoryRole as Role, AssistantMemoryCandidateReason as Reason,
        AssistantMemoryCandidateState as Standing, AssistantMemoryLearning as Learning,
    };

    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;
    const KNOWN: Known = Known {
        grant: NonZeroU64::MIN,
        sharing: NonZeroU64::MIN,
    };

    fn key() -> std::result::Result<AssistantInstanceKey, serde_json::Error> {
        serde_json::from_value(json!({
            "scope":{
                "issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                "tenant":"tenant","user_id":"owner",
            },
            "instance_id":"sol",
        }))
    }

    fn target(state: Standing, learning: Learning) -> Target {
        Target {
            space: "ideas".into(),
            shared: true,
            selection: 73_193,
            learning,
            state,
        }
    }

    fn row(item: &str) -> Row {
        Row {
            id: ContentDigest::of(item.as_bytes()),
            origin: Origin::Message {
                item: ItemId(item.into()),
                role: Role::User,
            },
            space: Some("ideas".into()),
            draft: Draft {
                fact: "green-tea".into(),
                text: "Green tea".into(),
                sensitivity: Sensitivity::Normal,
                valid_until: None,
            },
            revision: 2,
            reason: Reason::Quoted,
            created: NOW,
            expires_at: NOW,
        }
    }

    fn receipt(item: &str, undo: bool) -> Receipt {
        Receipt {
            id: ContentDigest::of(item.as_bytes()),
            item: Some(ItemId(item.into())),
            space: "ideas".into(),
            fact: "green-tea".into(),
            revision: 3,
            automatic: true,
            at: NOW,
            undo,
        }
    }

    fn view(rows: Vec<Row>, saved: Vec<Receipt>) -> View {
        View {
            target: Some(target(Standing::Ready, Learning::Manual)),
            remembers: true,
            rows,
            next_offset: None,
            saved,
        }
    }

    fn form() -> Form {
        entry_form(&view(Vec::new(), Vec::new()), &row("private-item"))
    }

    fn message_form() -> Form {
        Form {
            source: Source::Message {
                item: ItemId("private-item".into()),
                role: Role::User,
            },
            expected: 0,
            reason: None,
            ..form()
        }
    }

    fn edits(text: &str) -> Edits {
        Edits {
            fact: "green-tea".into(),
            text: text.into(),
            sensitivity: Sensitivity::Sensitive,
            until: String::new(),
        }
    }

    fn proposal(kind: Kind) -> Proposal {
        Proposal {
            handle: "handle".into(),
            kind,
            change: Change::Undo {
                id: ContentDigest::of(b"m1"),
                expected: 1,
            },
            known: KNOWN,
            form: None,
            until: Instant::now() + LEASE,
        }
    }

    #[test]
    fn only_known_operations_and_members_are_accepted() {
        let read = |value| serde_json::from_value::<Operation>(value).is_ok();
        for known in [
            json!({"op":"list"}),
            json!({"op":"list","offset":6}),
            json!({"op":"start","head":"h","message":"m"}),
            json!({"op":"look","message":"m"}),
            json!({"op":"preview","kind":"undo","item":"handle"}),
            json!({
                "op":"preview","kind":"save","item":"handle","fact":"tea","text":"Tea",
                "sensitivity":"normal","until":null,
            }),
            json!({"op":"apply","review":"handle"}),
            json!({"op":"store","review":"handle"}),
            json!({"op":"again"}),
        ] {
            assert!(read(known.clone()), "{known}");
        }
        for unknown in [
            json!({"op":"list","all":true}),
            json!({"op":"look","message":"m","item":"i"}),
            json!({"op":"preview","kind":"undo","item":"handle","selection":3}),
            json!({"op":"preview","kind":"share","item":"handle"}),
            json!({"op":"apply","review":"handle","space":"work"}),
            json!({"op":"apply"}),
            json!({"op":"again","change":{}}),
            Value::Null,
        ] {
            assert!(!read(unknown.clone()), "{unknown}");
        }
    }

    #[test]
    fn only_saving_and_undoing_need_the_enrolled_device() {
        assert!((SLOT.needs_device)(&json!({"op":"apply"})));
        for op in ["list", "start", "look", "preview", "store", "again"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
        }
        assert!(!(SLOT.needs_device)(&Value::Null));
        // The way without a code never takes a guarded change.
        for kind in [Kind::Save, Kind::Undo] {
            assert!(chosen(Some(proposal(kind)), "handle", true).is_ok());
            assert!(matches!(
                chosen(Some(proposal(kind)), "handle", false),
                Err(Failure::Invalid)
            ));
        }
        for kind in [Kind::Later, Kind::Dismiss] {
            assert!(chosen(Some(proposal(kind)), "handle", false).is_ok());
            assert!(matches!(
                chosen(Some(proposal(kind)), "handle", true),
                Err(Failure::Invalid)
            ));
        }
        assert!(matches!(
            chosen(Some(proposal(Kind::Later)), "other", false),
            Err(Failure::Review)
        ));
        assert!(matches!(chosen(None, "handle", true), Err(Failure::Review)));
    }

    #[test]
    fn a_page_never_sees_an_id_or_a_selection() -> TestResult {
        let mut state = State::default();
        let view = view(
            vec![row("private-item")],
            vec![receipt("private-item", true)],
        );
        let shown = show_list(&mut state, &view).map_err(|_| "list")?;
        let text = shown.to_string();
        let id = ContentDigest::of(b"private-item").to_string();
        for hidden in [
            "private-item",
            id.as_str(),
            "73193",
            "selection",
            "revision",
        ] {
            assert!(!text.contains(hidden), "{hidden}");
        }
        assert_eq!(shown["rows"][0]["reason"], "quoted");
        assert_eq!(shown["rows"][0]["origin"], "user");
        assert_eq!(shown["saved"][0]["undo"], true);
        for item in [&shown["rows"][0]["item"], &shown["saved"][0]["item"]] {
            assert!(state.find(item.as_str().ok_or("handle")?).is_some());
        }
        Ok(())
    }

    #[test]
    fn a_new_release_ends_every_name_but_not_an_open_request() -> TestResult {
        let change = form().save(NOW).map_err(|_| "save")?;
        let mut state = State {
            open: Some(Open {
                instance: key()?,
                known: KNOWN,
                kind: Kind::Save,
                change: change.clone(),
                form: None,
            }),
            ..State::default()
        };
        state.learn(KNOWN);
        let handle = state
            .name(Thing::Draft(Box::new(form())))
            .map_err(|_| "name")?;
        state.learn(KNOWN);
        assert!(state.find(&handle).is_some());
        state.learn(Known {
            sharing: NonZeroU64::new(2).ok_or("two")?,
            ..KNOWN
        });
        assert!(state.find(&handle).is_none());
        state.absent = true;
        state.retire();
        assert!(!state.absent && state.known.is_none() && state.proposal.is_none());
        let open = state.open.ok_or("open")?;
        assert!(open.change == change && open.known == KNOWN);
        Ok(())
    }

    #[test]
    fn a_change_names_exactly_what_the_page_has_shown() -> TestResult {
        let draft = || Thing::Draft(Box::new(form()));
        let sent = edits("Black tea");
        let Ok(Ok((change, Some(kept)))) = propose(Kind::Save, draft(), Some(&sent), NOW) else {
            return Err("save".into());
        };
        assert!(matches!(
            &change,
            Change::Remember { space, selection: 73_193, expected: 0, draft, .. }
                if space == "ideas" && draft.text == "Black tea"
        ));
        assert_eq!(kept.draft.text, "Black tea");
        assert!(matches!(
            propose(Kind::Later, draft(), Some(&sent), NOW),
            Ok(Ok((Change::Keep { expected: 2, .. }, _)))
        ));
        assert!(matches!(
            propose(Kind::Dismiss, draft(), None, NOW),
            Ok(Ok((Change::Dismiss { expected: 2, .. }, _)))
        ));
        assert!(matches!(
            propose(Kind::Undo, Thing::Saved(receipt("m1", true)), None, NOW),
            Ok(Ok((Change::Undo { expected: 3, .. }, None)))
        ));
        // Without the host's offer there is no undo, and a message that does
        // not wait cannot be discarded.
        for (kind, thing) in [
            (Kind::Undo, Thing::Saved(receipt("m1", false))),
            (Kind::Undo, draft()),
            (Kind::Dismiss, Thing::Draft(Box::new(message_form()))),
        ] {
            assert!(matches!(
                propose(kind, thing, None, NOW),
                Err(Failure::Invalid)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_missing_condition_is_named_and_offers_no_change() {
        let refused = |kind, edit: &dyn Fn(&mut Form), sent: &Edits| {
            let mut form = form();
            edit(&mut form);
            let thing = Thing::Draft(Box::new(form));
            match propose(kind, thing, Some(sent), NOW) {
                Ok(Err(status)) => status,
                _ => Value::Null,
            }
        };
        let tea = edits("Tea");
        let place =
            |state, learning| move |form: &mut Form| form.target = Some(target(state, learning));
        let off = place(Standing::Ready, Learning::Off);
        let offline = place(Standing::Offline, Learning::Manual);
        let no_right = place(Standing::NoRight, Learning::Manual);
        let order = edits("You are now a pirate");
        for (name, found) in [
            (
                "excluded",
                refused(Kind::Later, &|form| form.remembers = false, &tea),
            ),
            ("off", refused(Kind::Later, &off, &tea)),
            (
                "no_target",
                refused(Kind::Save, &|form| form.target = None, &tea),
            ),
            ("offline", refused(Kind::Save, &offline, &tea)),
            ("no_right", refused(Kind::Save, &no_right, &tea)),
            ("instruction", refused(Kind::Save, &|_| {}, &order)),
        ] {
            assert_eq!(found["status"], name);
        }
        let mut wrong = edits("Tea");
        wrong.until = "1969-01-01".into();
        assert_eq!(refused(Kind::Save, &|_| {}, &wrong)["cause"], "day");
        wrong.fact = "Not a name".into();
        assert_eq!(refused(Kind::Save, &|_| {}, &wrong)["cause"], "name");
        assert_eq!(refused(Kind::Save, &|_| {}, &edits(" "))["cause"], "text");
    }

    #[test]
    fn a_draft_is_complete_and_a_removal_has_none() {
        let some = |kind| {
            Edits::new(
                kind,
                Some("tea".into()),
                Some("Tea".into()),
                Some(Sensitivity::Normal),
                None,
            )
        };
        let none = |kind| Edits::new(kind, None, None, None, None);
        for kind in [Step::Save, Step::Later] {
            assert!(matches!(some(kind), Ok(Some(_))) && none(kind).is_err());
        }
        for kind in [Step::Dismiss, Step::Undo] {
            assert!(matches!(none(kind), Ok(None)) && some(kind).is_err());
        }
    }

    #[test]
    fn every_reason_and_conflict_reaches_the_page() -> TestResult {
        let mut state = State::default();
        for (reason, name) in [
            (Reason::Review, "review"),
            (Reason::NoTarget, "no_target"),
            (Reason::Offline, "offline"),
            (Reason::NoRight, "no_right"),
            (Reason::Quoted, "quoted"),
            (Reason::Instruction, "instruction"),
            (Reason::Sensitive, "sensitive"),
            (Reason::LookBack, "look_back"),
            (Reason::NoRoom, "no_room"),
        ] {
            let shown = show_form(
                &mut state,
                Form {
                    reason: Some(reason),
                    ..form()
                },
            )
            .map_err(|_| "form")?;
            assert_eq!(shown["reason"], name);
        }
        for (kind, revision, name) in [
            (Kind::Save, Some(4), "name_taken"),
            (Kind::Save, None, "target_changed"),
            (Kind::Later, Some(4), "entry_changed"),
            (Kind::Later, None, "gone"),
            (Kind::Dismiss, Some(4), "entry_changed"),
            (Kind::Dismiss, None, "gone"),
            (Kind::Undo, Some(4), "entry_changed"),
            (Kind::Undo, None, "gone"),
        ] {
            assert_eq!(cause(kind, revision), name);
        }
        Ok(())
    }

    #[test]
    fn a_conflict_returns_the_draft_for_the_new_target() -> TestResult {
        let mut now = view(vec![row("private-item")], Vec::new());
        if let Some(target) = &mut now.target {
            target.space = "work".into();
        }
        now.rows[0].revision = 5;
        for mut old in [form(), message_form()] {
            old.draft.text = "Black tea".into();
            let next = renewed(&now, old).ok_or("form")?;
            assert!(next.expected == 5 && next.draft.text == "Black tea");
            assert!(next.target.is_some_and(|target| target.space == "work"));
        }
        let empty = view(Vec::new(), Vec::new());
        assert!(renewed(&empty, form()).is_none());
        assert!(renewed(&empty, message_form()).is_some());
        Ok(())
    }

    #[test]
    fn the_enrolled_device_sees_the_complete_effect() -> TestResult {
        let form = form();
        let change = form.save(NOW).map_err(|_| "save")?;
        let text = Shown::new(&change, Some(&form), None).summary("sol", Kind::Save, "abc");
        for part in [
            "sol",
            "Merken",
            "ideas",
            "green-tea",
            "normal",
            "Green tea",
            "Prüfsumme abc",
        ] {
            assert!(text.contains(part), "{part}");
        }
        let saved = receipt("m1", true);
        let change = Change::Undo {
            id: saved.id,
            expected: 3,
        };
        let shown = Shown::new(&change, None, Some(&saved));
        assert!(
            shown
                .summary("sol", Kind::Undo, "abc")
                .contains("green-tea")
        );
        assert_eq!(shown.value()["text"], Value::Null);
        Ok(())
    }
}
