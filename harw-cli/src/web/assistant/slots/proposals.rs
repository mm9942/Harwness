//! Suggestions for the owner to decide on. They are read, previewed and
//! decided once. Revisions, target IDs, request IDs and the review token of
//! the host stay in this bridge. A decision without an answer is never sent
//! again, and only its state is read. Every list belongs to one conversation.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::uia::AssistantInstanceKey;
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    ASSISTANT_REVIEW_SECS, AssistantIntentBlock as Block, AssistantIntentBody as Body,
    AssistantIntentDecision as Decision, AssistantIntentRow as Row, AssistantIntentState as Phase,
    AssistantIntentTarget as Target, AssistantIntentsAction as Call,
    AssistantIntentsReply as Reply, AssistantIntentsResult as Outcome, AssistantThreadId,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
    ThreadId,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline, token};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    run,
    ..Slot::HIDDEN
};

/// The host accepts a decision for this long after its preview.
const LEASE: Duration = Duration::from_secs(ASSISTANT_REVIEW_SECS.unsigned_abs());
/// Pages of one list. What is beyond them is announced as missing.
const PAGES: usize = 8;
/// Ended suggestions of this selection that stay on display.
const DONE: usize = 16;
/// Decisions without a final answer. With more of them nothing is sent.
const SENT: usize = 32;
/// Ended rows that one list looks up.
const LOOKUPS: usize = 4;

/// Belongs to one selection. Only sent decisions outlive it.
#[derive(Default)]
pub(in super::super) struct State {
    /// None means not asked.
    offered: Option<bool>,
    writable: bool,
    /// The host has more open suggestions than were read.
    partial: bool,
    /// This host refused the list with every kind.
    older: bool,
    /// The conversation of this view. None is the main one.
    thread: Option<AssistantThreadId>,
    rows: Vec<Row>,
    /// Results that the list of open suggestions no longer has, newest first.
    done: Vec<Row>,
    /// One host preview. It is sent at most once.
    review: Option<Review>,
    sent: Vec<Sent>,
}

struct Review {
    handle: String,
    request_id: String,
    id: String,
    expected: u64,
    decision: Decision,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
}

/// A decision without a final answer.
struct Sent {
    instance: AssistantInstanceKey,
    thread: Option<AssistantThreadId>,
    id: String,
    request_id: String,
    /// The host accepts this decision no longer. Before that an unknown
    /// request may still arrive.
    final_after: Instant,
}

impl State {
    pub(in super::super) fn retire(&mut self) {
        let sent = std::mem::take(&mut self.sent);
        *self = Self {
            sent,
            ..Self::default()
        };
    }

    /// Nothing of one conversation is shown or decided in another one.
    fn enter(&mut self, thread: Option<AssistantThreadId>) {
        if self.thread != thread {
            self.thread = thread;
            self.rows.clear();
            self.done.clear();
            self.partial = false;
            self.review = None;
        }
    }

    /// The host has no such function.
    fn withdraw(&mut self) {
        self.retire();
        self.offered = Some(false);
    }

    /// Sent decisions of the conversation on display.
    fn sent_here(&self, instance: &AssistantInstanceKey) -> impl Iterator<Item = &Sent> {
        self.sent
            .iter()
            .filter(move |sent| sent.instance == *instance && sent.thread == self.thread)
    }

    fn find_sent(&self, instance: &AssistantInstanceKey, id: &str) -> Option<&Sent> {
        self.sent_here(instance).find(|sent| sent.id == id)
    }

    /// Takes over a complete list. A suggestion whose decision has no answer
    /// yet keeps its former row, even if the list no longer has it.
    fn adopt(
        &mut self,
        instance: &AssistantInstanceKey,
        mut rows: Vec<Row>,
        writable: bool,
        partial: bool,
    ) {
        for row in std::mem::take(&mut self.rows) {
            if !rows.iter().any(|open| open.id == row.id)
                && self.find_sent(instance, &row.id).is_some()
            {
                rows.push(row);
            }
        }
        self.done
            .retain(|row| !rows.iter().any(|open| open.id == row.id));
        self.offered = Some(true);
        self.writable = writable;
        self.partial = partial;
        self.rows = rows;
    }

    /// Records what became of a sent decision. Only a final state ends it.
    fn settle(&mut self, instance: &AssistantInstanceKey, row: Row) -> &'static str {
        let waiting = matches!(
            row.state,
            Phase::Confirmed | Phase::Started | Phase::Uncertain
        );
        if waiting {
            self.done.retain(|known| known.id != row.id);
            match self.rows.iter_mut().find(|known| known.id == row.id) {
                Some(known) => *known = row,
                None => self.rows.insert(0, row),
            }
            return "waiting";
        }
        self.forget(instance, &row.id);
        if matches!(row.state, Phase::Pending | Phase::NeedsAnswer) {
            if let Some(known) = self.rows.iter_mut().find(|known| known.id == row.id) {
                *known = row;
            }
            return "settled";
        }
        self.rows.retain(|known| known.id != row.id);
        self.done.retain(|known| known.id != row.id);
        self.done.insert(0, row);
        self.done.truncate(DONE);
        "settled"
    }

    fn forget(&mut self, instance: &AssistantInstanceKey, id: &str) {
        let thread = &self.thread;
        self.sent
            .retain(|sent| sent.id != id || sent.instance != *instance || sent.thread != *thread);
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List {},
    Preview {
        id: String,
        decision: Decision,
    },
    /// The handle of the preview on display.
    Apply {
        review: String,
    },
    /// Reads what became of the last decision on this suggestion.
    Status {
        id: String,
    },
}

fn available(session: &Session) -> bool {
    let possible = conversation(session.chat.thread()).is_ok();
    offered(&session.proposals, possible)
        && session.permissions.as_ref().is_some_and(|grant| {
            [Capability::Discover, Capability::ReadConversation]
                .iter()
                .all(|right| grant.capabilities.contains(right))
        })
}

/// Unknown is worth a question. `possible` tells whether this conversation
/// can have suggestions.
fn offered(state: &State, possible: bool) -> bool {
    possible && state.offered != Some(false)
}

/// The conversation whose suggestions belong on display. None is the main one.
/// A project has none, and an unreadable ID never means the main one.
fn conversation(thread: Option<&ThreadId>) -> Result<Option<AssistantThreadId>> {
    let Some(thread) = thread else {
        return Ok(None);
    };
    AssistantThreadId::parse(thread.as_str())
        .ok()
        .filter(|thread| thread.project_part().is_none())
        .map(Some)
        .ok_or(Failure::Unsupported)
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(handle(session, home, operation))
}

async fn handle(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    // This comes first: a preview of another conversation is never sent here.
    let thread = conversation(session.chat.thread())?;
    session.proposals.enter(thread);
    // Any further step ends an earlier preview, even an unreadable one.
    let review = session.proposals.review.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    match operation {
        Operation::List {} => list(session, home, None).await,
        Operation::Preview { id, decision } => preview(session, home, id, decision).await,
        Operation::Apply { review: handle } => {
            let review = review
                .filter(|review| review.handle == handle)
                .ok_or(Failure::Review)?;
            apply(session, home, review).await
        }
        Operation::Status { id } => status(session, home, id).await,
    }
}

/// How the last step ended, for one suggestion or for the whole list.
struct Note {
    kind: &'static str,
    id: Option<String>,
    reason: Option<Block>,
}

impl Note {
    fn on(kind: &'static str, id: &str) -> Self {
        Self {
            kind,
            id: Some(id.to_owned()),
            reason: None,
        }
    }
}

fn instance(session: &Session) -> Result<AssistantInstanceKey> {
    session
        .selection
        .presentation()
        .map(|view| view.instance.key.clone())
        .ok_or(Failure::Changed)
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
        .min(session.grant_until.ok_or(Failure::Expired)?)
        .min(start + LEASE))
}

/// Only the refusal of the session itself means a missing function.
fn missing(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                )
    )
}

enum Answer {
    Reply(Box<Reply>, Instant),
    /// The host has no such function.
    Missing,
    /// An older host refuses the list with every kind.
    Refused,
    /// No usable answer. The chat stays as it is.
    Failed(&'static str),
}

/// One page of the open suggestions. Only the first form names every kind.
fn listing(
    all: bool,
    thread: Option<AssistantThreadId>,
    offset: u16,
    expected: Option<u64>,
) -> Call {
    if all {
        Call::ListAll {
            thread,
            include_closed: false,
            offset,
            expected,
        }
    } else {
        Call::List {
            thread,
            include_closed: false,
            offset,
            expected,
        }
    }
}

/// One exchange. It is never repeated here. After a sent decision every
/// failure is uncertain.
async fn exchange(
    session: &mut Session,
    home: &Path,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let start = Instant::now();
    let lease = lease(session, start)?;
    if !current(session, home, lease) {
        return Err(Failure::Expired);
    }
    let until = limit.map_or(lease, |limit| limit.min(lease));
    let writing = action.writes();
    let first = matches!(action, Call::ListAll { offset: 0, .. });
    let result = session
        .client
        .intents_if_current(&session.selection, grant, action, || {
            current(session, home, until)
        })
        .await;
    let reply = match result {
        Ok(reply) => reply,
        // This device refused the request itself, so nothing was sent.
        Err(SdkError::InvalidInput { .. }) if writing => return Ok(Answer::Failed("expired")),
        Err(_) if writing => return Ok(Answer::Failed("uncertain")),
        Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)) if first => {
            return Ok(Answer::Refused);
        }
        Err(error) if missing(&error) => return Ok(Answer::Missing),
        Err(error) => {
            return match Failure::from(error) {
                Failure::Busy => Ok(Answer::Failed("busy")),
                Failure::Offline => Ok(Answer::Failed("unavailable")),
                // A withdrawn grant still ends the login here.
                _ => {
                    session.refresh_permissions().await?;
                    Ok(Answer::Failed("unavailable"))
                }
            };
        }
    };
    if reply.grant_revision != grant {
        return Ok(Answer::Failed(if writing {
            "uncertain"
        } else {
            "unavailable"
        }));
    }
    Ok(Answer::Reply(Box::new(reply), start))
}

enum Read {
    Done,
    Missing,
    Failed(&'static str),
}

/// Reads the open suggestions, one page after the other. Only a complete walk
/// replaces the former rows.
async fn read(session: &mut Session, home: &Path) -> Result<Read> {
    let mut rows: Vec<Row> = Vec::new();
    let (mut offset, mut expected, mut pages, mut again) = (0, None, 0, true);
    let thread = session.proposals.thread.clone();
    let mut all = !session.proposals.older;
    let (writable, partial) = loop {
        let call = listing(all, thread.clone(), offset, expected);
        let reply = match exchange(session, home, call, None).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing => return Ok(Read::Missing),
            // Nothing is read yet, and the shorter form is asked for once.
            Answer::Refused if all => {
                all = false;
                continue;
            }
            Answer::Refused => return Ok(Read::Failed("unavailable")),
            Answer::Failed(reason) => return Ok(Read::Failed(reason)),
        };
        match reply.result {
            Outcome::Proposals {
                rows: page,
                next_offset,
            } => {
                for row in page {
                    if rows.iter().any(|known| known.id == row.id) {
                        return Ok(Read::Failed("unavailable"));
                    }
                    rows.push(row);
                }
                pages += 1;
                match next_offset {
                    Some(next) if pages < PAGES => {
                        expected = Some(reply.revision);
                        offset = next;
                    }
                    next => break (reply.writable, next.is_some()),
                }
            }
            // The list changed between two pages. It is read once more.
            Outcome::Conflict {} if again => {
                again = false;
                rows.clear();
                (offset, expected, pages) = (0, None, 0);
            }
            _ => return Ok(Read::Failed("unavailable")),
        }
    };
    session.proposals.older = !all;
    let instance = instance(session)?;
    // A decided suggestion leaves the list, and its result is known only by
    // the request.
    let ended: Vec<String> = session
        .proposals
        .sent_here(&instance)
        .filter(|sent| !rows.iter().any(|row| row.id == sent.id))
        .map(|sent| sent.id.clone())
        .take(LOOKUPS)
        .collect();
    session.proposals.adopt(&instance, rows, writable, partial);
    for id in ended {
        match look(session, home, &id).await? {
            Look::Missing => return Ok(Read::Missing),
            Look::Gone => session.proposals.rows.retain(|row| row.id != id),
            Look::Note(_) => {}
        }
    }
    Ok(Read::Done)
}

/// The current list below the result of the last step.
async fn list(session: &mut Session, home: &Path, note: Option<Note>) -> Result<Value> {
    let note = match read(session, home).await? {
        Read::Done => note,
        Read::Missing => return Ok(withdraw(session)),
        // The result counts more than a fresh list.
        Read::Failed(reason) => note.or(Some(Note {
            kind: reason,
            id: None,
            reason: None,
        })),
    };
    show(session, note)
}

fn withdraw(session: &mut Session) -> Value {
    session.proposals.withdraw();
    json!({"status":"unsupported"})
}

async fn preview(
    session: &mut Session,
    home: &Path,
    id: String,
    decision: Decision,
) -> Result<Value> {
    let instance = instance(session)?;
    let state = &session.proposals;
    let row = state
        .rows
        .iter()
        .find(|row| row.id == id)
        .ok_or(Failure::Page)?;
    if state.find_sent(&instance, &id).is_some() || state.sent.len() >= SENT {
        return show(session, Some(Note::on("unsettled", &id)));
    }
    if !state.writable {
        return show(session, Some(Note::on("protected", &id)));
    }
    if !fits(row, decision, Timestamp::now()) {
        return show(session, Some(Note::on("changed", &id)));
    }
    let (expected, block) = (row.revision, row.block);
    let grant = grant_revision(session)?;
    let call = Call::Preview {
        id: id.clone(),
        expected,
        decision,
    };
    let (reply, start) = match exchange(session, home, call, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Missing => return Ok(withdraw(session)),
        Answer::Refused => return show(session, Some(Note::on("unavailable", &id))),
        Answer::Failed(reason) => return show(session, Some(Note::on(reason, &id))),
    };
    let (review, review_until, mut shown) = match reply.result {
        Outcome::Review {
            review,
            review_until,
            row,
        } => (review, review_until, *row),
        result => return declined(session, home, &id, result).await,
    };
    // A late answer closes this preview only.
    let Ok(until) = grant_deadline(start, reply.checked_at, review_until) else {
        return show(session, Some(Note::on("expired", &id)));
    };
    let until = until.min(lease(session, start)?);
    // The preview does not name what blocks a confirmation.
    shown.block = shown.block.or(block);
    if let Some(known) = session.proposals.rows.iter_mut().find(|row| row.id == id) {
        *known = shown;
    }
    session.proposals.review = Some(Review {
        handle: token()?,
        // Made once for this review and never again.
        request_id: token()?,
        id,
        expected,
        decision,
        review,
        review_until,
        until,
        grant,
    });
    show(session, None)
}

/// An answer without an effect. A conflict is normal, for example after the
/// time of a reminder has passed, so the new state is read and shown.
async fn declined(session: &mut Session, home: &Path, id: &str, result: Outcome) -> Result<Value> {
    match result {
        Outcome::Refused { reason } => show(
            session,
            Some(Note {
                reason: Some(reason),
                ..Note::on("refused", id)
            }),
        ),
        Outcome::Protected {} => {
            session.proposals.writable = false;
            show(session, Some(Note::on("protected", id)))
        }
        _ => list(session, home, Some(Note::on("changed", id))).await,
    }
}

async fn apply(session: &mut Session, home: &Path, review: Review) -> Result<Value> {
    let id = review.id;
    if review.until <= Instant::now() || review.grant != grant_revision(session)? {
        return show(session, Some(Note::on("expired", &id)));
    }
    let instance = instance(session)?;
    // Recorded before the call, so that no failure can lose it.
    session.proposals.sent.push(Sent {
        instance: instance.clone(),
        thread: session.proposals.thread.clone(),
        id: id.clone(),
        request_id: review.request_id.clone(),
        final_after: Instant::now() + LEASE,
    });
    let call = Call::Apply {
        id: id.clone(),
        expected: review.expected,
        decision: review.decision,
        review: review.review,
        review_until: review.review_until,
        request_id: review.request_id,
    };
    let reply = match exchange(session, home, call, Some(review.until)).await {
        Ok(Answer::Reply(reply, _)) => *reply,
        Ok(Answer::Failed("expired")) => {
            session.proposals.forget(&instance, &id);
            return show(session, Some(Note::on("expired", &id)));
        }
        Ok(Answer::Failed(_) | Answer::Refused | Answer::Missing) => {
            return show(session, Some(Note::on("uncertain", &id)));
        }
        Err(failure) => {
            // Only a check before the request ends here, so nothing was sent.
            session.proposals.forget(&instance, &id);
            return Err(failure);
        }
    };
    match reply.result {
        Outcome::Applied { row, .. } if row.id == id => {
            let kind = session.proposals.settle(&instance, *row);
            show(session, Some(Note::on(kind, &id)))
        }
        result @ (Outcome::Refused { .. } | Outcome::Conflict {} | Outcome::Protected {}) => {
            session.proposals.forget(&instance, &id);
            declined(session, home, &id, result).await
        }
        // An unexpected answer to a sent decision proves nothing.
        _ => show(session, Some(Note::on("uncertain", &id))),
    }
}

enum Look {
    Note(&'static str),
    /// The host certainly did not accept this decision and never will.
    Gone,
    Missing,
}

/// Reads what became of a sent decision. It is never sent again.
async fn look(session: &mut Session, home: &Path, id: &str) -> Result<Look> {
    let instance = instance(session)?;
    let sent = session
        .proposals
        .find_sent(&instance, id)
        .ok_or(Failure::Page)?;
    let asked = Instant::now();
    let last = is_final(sent, asked);
    let call = Call::Status {
        request_id: sent.request_id.clone(),
    };
    let reply = match exchange(session, home, call, None).await? {
        Answer::Reply(reply, _) => *reply,
        Answer::Missing => return Ok(Look::Missing),
        Answer::Refused => return Ok(Look::Note("unavailable")),
        Answer::Failed(reason) => return Ok(Look::Note(reason)),
    };
    match reply.result {
        Outcome::Outcome { row: Some(row) } if row.id == id => {
            Ok(Look::Note(session.proposals.settle(&instance, *row)))
        }
        Outcome::Outcome { row: None } if last => {
            session.proposals.forget(&instance, id);
            Ok(Look::Gone)
        }
        Outcome::Outcome { row: None } => Ok(Look::Note("not_received")),
        _ => Ok(Look::Note("unavailable")),
    }
}

/// An unknown request is a final answer only after the end of its review.
fn is_final(sent: &Sent, asked: Instant) -> bool {
    asked >= sent.final_after
}

async fn status(session: &mut Session, home: &Path, id: String) -> Result<Value> {
    match look(session, home, &id).await? {
        Look::Note(kind) => show(session, Some(Note::on(kind, &id))),
        Look::Gone => list(session, home, Some(Note::on("not_done", &id))).await,
        Look::Missing => Ok(withdraw(session)),
    }
}

/// Whether the state of a suggestion allows this decision. The host decides
/// again.
fn fits(row: &Row, decision: Decision, now: Timestamp) -> bool {
    match decision {
        Decision::Confirm => row.confirmable(now),
        Decision::Dismiss => matches!(row.state, Phase::Pending | Phase::NeedsAnswer),
        Decision::Retract => row.state == Phase::Confirmed,
    }
}

fn show(session: &Session, note: Option<Note>) -> Result<Value> {
    Ok(view(
        &session.proposals,
        &instance(session)?,
        note,
        Timestamp::now(),
    ))
}

/// The complete view. The former answer never has to be kept beside it.
fn view(
    state: &State,
    instance: &AssistantInstanceKey,
    note: Option<Note>,
    now: Timestamp,
) -> Value {
    let rows: Vec<Value> = state
        .rows
        .iter()
        .chain(&state.done)
        .map(|row| {
            let unsettled = state.find_sent(instance, &row.id).is_some();
            show_row(row, state.writable && !unsettled, unsettled, now)
        })
        .collect();
    json!({
        "status":"proposals", "thread":state.thread,
        "writable":state.writable, "partial":state.partial, "rows":rows,
        "outcome":note.map(|note| json!({"kind":note.kind, "id":note.id, "reason":note.reason})),
        "review":state.review.as_ref().map(|review| json!({
            "review":review.handle, "id":review.id, "decision":review.decision,
            "valid_ms":review.until.saturating_duration_since(Instant::now()).as_millis(),
        })),
    })
}

fn show_row(row: &Row, open: bool, unsettled: bool, now: Timestamp) -> Value {
    let may = |decision| open && fits(row, decision, now);
    json!({
        "id":row.id, "message":row.source.message, "body":show_body(&row.body),
        "state":row.state, "question":row.question,
        "candidates":row.candidates.iter().map(show_target).collect::<Vec<_>>(),
        "block":row.block,
        "receipt":row.receipt.as_ref().map(|receipt| json!({
            "kind":receipt.target.kind, "label":receipt.target.label,
            "recorded_at":receipt.recorded_at,
        })),
        "created_at":row.created_at, "expires_at":row.expires_at,
        "confirm":may(Decision::Confirm), "dismiss":may(Decision::Dismiss),
        "retract":may(Decision::Retract), "unsettled":unsettled,
    })
}

/// The ID and the revision of a target stay here.
fn show_target(target: &Target) -> Value {
    json!({"kind":target.kind, "label":target.label})
}

fn show_body(body: &Body) -> Value {
    let target = match body {
        Body::Watch { target, .. } | Body::Survey { target, .. } | Body::Cancel { target } => {
            target.as_ref()
        }
        Body::Correct { target, .. } => Some(target),
        _ => None,
    };
    let mut shown = json!(body);
    if let Some(target) = target {
        shown["target"] = show_target(target);
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn key(id: &str) -> std::result::Result<AssistantInstanceKey, serde_json::Error> {
        serde_json::from_value(json!({
            "scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                "tenant": "t", "user_id": "owner"}, "instance_id": id,
        }))
    }

    fn row(id: &str, state: &str) -> std::result::Result<Row, serde_json::Error> {
        let mut row = json!({
            "id":id, "revision":7,
            "source":{"message":"item-1", "digest":"b2".repeat(32)},
            "body":{"kind":"cancel", "target":
                {"kind":"work", "id":"private-target", "revision":3, "label":"Garden"}},
            "state":state, "candidates":[],
            "created_at":"2026-01-02T09:00:00Z", "expires_at":"2026-01-20T09:00:00Z",
        });
        if state == "needs_answer" {
            row["question"] = json!("target");
            row["body"] = json!({"kind":"cancel"});
            row["candidates"] =
                json!([{"kind":"work", "id":"private-candidate", "label":"Garden"}]);
        }
        if state == "applied" {
            row["receipt"] = json!({
                "target":{"kind":"work", "id":"private-receipt", "label":"Garden"},
                "receipt":"ef".repeat(32), "recorded_at":"2026-01-02T10:00:00Z",
            });
        }
        serde_json::from_value(row)
    }

    fn now() -> std::result::Result<Timestamp, jiff::Error> {
        "2026-01-03T09:00:00Z".parse()
    }

    fn sent(instance: AssistantInstanceKey, id: &str) -> Sent {
        Sent {
            instance,
            thread: None,
            id: id.into(),
            request_id: "private-request".into(),
            final_after: Instant::now() + LEASE,
        }
    }

    fn house() -> std::result::Result<AssistantThreadId, harwness_sdk::UiaProtocolError> {
        AssistantThreadId::parse("house")
    }

    fn review() -> Review {
        Review {
            handle: "handle".into(),
            request_id: "private-request".into(),
            id: "a".into(),
            expected: 7,
            decision: Decision::Confirm,
            review: "private-review".into(),
            review_until: Timestamp::UNIX_EPOCH,
            until: Instant::now() + LEASE,
            grant: NonZeroU64::MIN,
        }
    }

    #[test]
    fn an_operation_names_only_a_suggestion_or_a_handle() {
        let read = |value| serde_json::from_value::<Operation>(value).is_ok();
        for accepted in [
            json!({"op":"list"}),
            json!({"op":"preview","id":"a","decision":"confirm"}),
            json!({"op":"preview","id":"a","decision":"retract"}),
            json!({"op":"apply","review":"handle"}),
            json!({"op":"status","id":"a"}),
        ] {
            assert!(read(accepted.clone()), "{accepted}");
            assert!(!(SLOT.needs_device)(&accepted));
        }
        for refused in [
            json!({"op":"open"}),
            json!({"op":"list","include_closed":true}),
            json!({"op":"preview","id":"a"}),
            json!({"op":"preview","id":"a","decision":"start"}),
            json!({"op":"preview","id":"a","decision":"confirm","expected":7}),
            json!({"op":"apply"}),
            json!({"op":"apply","review":"handle","request_id":"r"}),
            json!({"op":"status","request_id":"r"}),
        ] {
            assert!(!read(refused.clone()), "{refused}");
        }
    }

    #[test]
    fn a_view_keeps_ids_revisions_and_tokens_in_the_bridge() -> TestResult {
        let state = State {
            offered: Some(true),
            writable: true,
            rows: vec![row("a", "pending")?, row("b", "needs_answer")?],
            done: vec![row("c", "applied")?],
            review: Some(review()),
            sent: vec![sent(key("one")?, "b")],
            ..State::default()
        };
        let note = Note {
            reason: Some(Block::Paused),
            ..Note::on("refused", "a")
        };
        let shown = view(&state, &key("one")?, Some(note), now()?);
        let text = shown.to_string();
        for hidden in [
            "private",
            "request_id",
            "revision",
            "digest",
            "\"review_until\"",
            &"b2".repeat(32),
            &"ef".repeat(32),
        ] {
            assert!(!text.contains(hidden), "{hidden}");
        }
        assert_eq!(shown["review"]["review"], json!("handle"));
        assert_eq!(
            shown["outcome"],
            json!({"kind":"refused","id":"a","reason":"paused"})
        );
        assert_eq!(
            shown["rows"][0]["body"]["target"],
            json!({"kind":"work","label":"Garden"})
        );
        assert_eq!(shown["thread"], Value::Null);
        // A missing part stays missing.
        assert!(shown["rows"][1]["body"].get("target").is_none());
        assert_eq!(shown["rows"][2]["receipt"]["label"], json!("Garden"));
        Ok(())
    }

    #[test]
    fn a_topic_is_shown_without_its_id() -> TestResult {
        let mut survey = row("a", "pending")?;
        survey.body = serde_json::from_value(json!({
            "kind":"survey", "text":"New varieties", "time_zone":"UTC",
            "due_at":"2026-01-04T09:00:00Z",
            "target":{"kind":"topic", "id":"private-topic", "revision":3, "label":"Garden"},
        }))?;
        let state = State {
            thread: Some(house()?),
            rows: vec![survey],
            ..State::default()
        };
        let shown = view(&state, &key("one")?, None, now()?);
        assert_eq!(shown["thread"], json!("house"));
        assert_eq!(
            shown["rows"][0]["body"]["target"],
            json!({"kind":"topic","label":"Garden"})
        );
        let text = shown.to_string();
        assert!(!text.contains("private") && !text.contains("revision"));
        Ok(())
    }

    #[test]
    fn only_sent_decisions_outlive_the_selection() -> TestResult {
        let mut state = State {
            offered: Some(true),
            writable: true,
            partial: true,
            older: true,
            thread: Some(house()?),
            rows: vec![row("a", "pending")?],
            done: vec![row("c", "applied")?],
            review: Some(review()),
            sent: vec![sent(key("one")?, "a")],
        };
        state.retire();
        assert!(state.offered.is_none() && !state.writable && !state.partial);
        assert!(!state.older && state.thread.is_none());
        assert!(state.rows.is_empty() && state.done.is_empty() && state.review.is_none());
        assert_eq!(state.sent.len(), 1);
        Ok(())
    }

    #[test]
    fn a_missing_function_and_a_project_offer_nothing() -> TestResult {
        let mut state = State::default();
        assert!(matches!(conversation(None), Ok(None)));
        let named = Some(house()?);
        let thread = ThreadId::try_from_str("house")?;
        assert!(matches!(conversation(Some(&thread)), Ok(found) if found == named));
        // Neither of them ever means the main conversation.
        for id in ["two words", &format!("project-{}", "a".repeat(64))] {
            let thread = ThreadId::try_from_str(id)?;
            assert!(conversation(Some(&thread)).is_err(), "{id}");
        }
        assert!(offered(&state, true) && !offered(&state, false));
        state.sent.push(sent(key("one")?, "a"));
        state.withdraw();
        assert!(!offered(&state, true));
        assert_eq!(state.sent.len(), 1);
        Ok(())
    }

    #[test]
    fn another_conversation_keeps_only_the_sent_decisions() -> TestResult {
        let one = key("one")?;
        let mut state = State {
            offered: Some(true),
            writable: true,
            partial: true,
            older: true,
            thread: None,
            rows: vec![row("a", "pending")?],
            done: vec![row("c", "applied")?],
            review: Some(review()),
            sent: vec![sent(one.clone(), "a")],
        };
        state.enter(None);
        assert!(state.rows.len() == 1 && state.done.len() == 1 && state.review.is_some());
        assert!(state.partial && state.find_sent(&one, "a").is_some());
        state.enter(Some(house()?));
        assert!(state.rows.is_empty() && state.done.is_empty() && state.review.is_none());
        assert!(!state.partial && state.older && state.writable);
        assert_eq!(state.offered, Some(true));
        // Only its own conversation finds or ends a decision.
        assert!(state.find_sent(&one, "a").is_none());
        state.forget(&one, "a");
        assert_eq!(state.sent.len(), 1);
        state.enter(None);
        assert!(state.find_sent(&one, "a").is_some());
        state.forget(&one, "a");
        assert!(state.sent.is_empty());
        Ok(())
    }

    #[test]
    fn both_forms_of_the_list_ask_for_the_same_page() -> TestResult {
        let named = Some(house()?);
        assert!(matches!(
            listing(true, named.clone(), 16, Some(7)),
            Call::ListAll { thread, include_closed: false, offset: 16, expected: Some(7) }
                if thread == named
        ));
        assert!(matches!(
            listing(false, named.clone(), 16, Some(7)),
            Call::List { thread, include_closed: false, offset: 16, expected: Some(7) }
                if thread == named
        ));
        Ok(())
    }

    #[test]
    fn an_unknown_request_is_final_only_after_its_review() -> TestResult {
        let sent = sent(key("one")?, "a");
        let end = sent.final_after;
        assert!(!is_final(&sent, end - Duration::from_secs(1)));
        assert!(is_final(&sent, end));
        Ok(())
    }

    #[test]
    fn each_state_has_only_its_own_decisions() -> TestResult {
        use Decision::{Confirm, Dismiss, Retract};
        let cases: [(&str, &[Decision]); 10] = [
            ("pending", &[Confirm, Dismiss]),
            ("needs_answer", &[Dismiss]),
            ("confirmed", &[Retract]),
            ("started", &[]),
            ("applied", &[]),
            ("failed", &[]),
            ("uncertain", &[]),
            ("dismissed", &[]),
            ("retracted", &[]),
            ("expired", &[]),
        ];
        for (state, offered) in cases {
            let row = row("a", state)?;
            for decision in [Confirm, Dismiss, Retract] {
                assert_eq!(
                    fits(&row, decision, now()?),
                    offered.contains(&decision),
                    "{state}"
                );
            }
        }
        let mut blocked = row("a", "pending")?;
        blocked.block = Some(Block::NotEnrolled);
        assert!(!fits(&blocked, Confirm, now()?) && fits(&blocked, Dismiss, now()?));
        Ok(())
    }

    #[test]
    fn a_decision_without_an_answer_blocks_a_second_one() -> TestResult {
        let mut state = State {
            writable: true,
            rows: vec![row("a", "pending")?],
            ..State::default()
        };
        let flags = |state: &State| -> std::result::Result<Vec<Value>, Box<dyn std::error::Error>> {
            let shown = view(state, &key("one")?, None, now()?);
            let names = ["confirm", "dismiss", "retract", "unsettled"];
            Ok(names.map(|name| shown["rows"][0][name].clone()).to_vec())
        };
        assert_eq!(
            flags(&state)?,
            [true, true, false, false].map(|flag| json!(flag))
        );
        // The same suggestion of another assistant is another one.
        state.sent.push(sent(key("two")?, "a"));
        assert_eq!(
            flags(&state)?,
            [true, true, false, false].map(|flag| json!(flag))
        );
        state.sent.push(sent(key("one")?, "a"));
        assert_eq!(
            flags(&state)?,
            [false, false, false, true].map(|flag| json!(flag))
        );
        state.sent.clear();
        state.writable = false;
        assert_eq!(flags(&state)?, [false; 4].map(|flag| json!(flag)));
        Ok(())
    }

    #[test]
    fn a_result_ends_a_decision_and_an_open_one_does_not() -> TestResult {
        let one = key("one")?;
        let mut state = State {
            rows: vec![row("a", "pending")?],
            sent: vec![sent(one.clone(), "a")],
            ..State::default()
        };
        for open in ["started", "uncertain"] {
            assert_eq!(state.settle(&one, row("a", open)?), "waiting");
            assert!(state.sent.len() == 1 && state.rows.len() == 1 && state.done.is_empty());
        }
        assert_eq!(state.settle(&one, row("a", "applied")?), "settled");
        assert!(state.sent.is_empty() && state.rows.is_empty() && state.done.len() == 1);
        Ok(())
    }

    #[test]
    fn a_list_keeps_only_an_unanswered_row_it_no_longer_has() -> TestResult {
        let one = key("one")?;
        let mut state = State {
            rows: vec![row("a", "pending")?, row("b", "pending")?],
            done: vec![row("c", "applied")?, row("d", "failed")?],
            sent: vec![sent(one.clone(), "a")],
            ..State::default()
        };
        state.adopt(
            &one,
            vec![row("e", "pending")?, row("d", "uncertain")?],
            true,
            false,
        );
        let ids = |rows: &[Row]| rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&state.rows), ["e", "d", "a"]);
        assert_eq!(ids(&state.done), ["c"]);
        assert!(state.offered == Some(true) && state.writable);
        Ok(())
    }
}
