//! Other chats of the owner, seen, instructed and stopped through the
//! assistant. The browser only sees random handles. Revisions, request IDs and
//! the host's review token stay in this bridge, and the browser sees a session
//! ID only for a chat without a name. A change is previewed first and sent
//! once. Only after the host has answered "requested" does the identical
//! request read what became of it. Nothing here answers an approval.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harw_types::SessionId;
use harwness_sdk::{
    AssistantApprovalNotice as Notice, AssistantSessionAction as Call,
    AssistantSessionChange as Change, AssistantSessionControlState as Done,
    AssistantSessionEvent as Event, AssistantSessionGrant as Grant,
    AssistantSessionMessage as Message, AssistantSessionReceipt as Receipt,
    AssistantSessionReply as Reply, AssistantSessionRequest as Request,
    AssistantSessionResult as Outcome, AssistantSessionRight as Right, AssistantSessionRow as Row,
    AssistantSessionScope as Scope, AssistantSessionState as ChatState,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline, token};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    run,
    ..Slot::HIDDEN
};

const LEASE: Duration = Duration::from_secs(90);
/// Second page of the list. A chat is searched on its own page and the first
/// two, because the host has no read for a single one.
const SECOND_PAGE: u16 = 20;
/// Rights that allow to open one chat. A notice alone does not.
const OPENING: [Right; 5] = [
    Right::ObserveMetadata,
    Right::ReadHistory,
    Right::Follow,
    Right::Steer,
    Right::Cancel,
];

/// Belongs to one selection and one grant.
#[derive(Default)]
pub(in super::super) struct State {
    /// The host does not serve this function to this device.
    absent: bool,
    known: Option<Known>,
    items: Vec<Item>,
    next_offset: Option<u16>,
    notices_next: Option<u16>,
    opened: Option<Opened>,
    proposal: Option<Proposal>,
    /// A change that the host has recorded as requested.
    open: Option<Requested>,
}

/// From the last answer of the host.
struct Known {
    grant: NonZeroU64,
    /// Every request except an Inspect repeats it.
    sharing: NonZeroU64,
    rights: Vec<Grant>,
}

/// The random name of one chat.
#[derive(Clone)]
struct Item {
    handle: String,
    session: SessionId,
    /// Page of the list that showed this chat.
    offset: u16,
    name: Option<String>,
}

/// What the next step can refer to.
#[derive(Clone)]
struct Opened {
    item: Item,
    state: Option<ChatState>,
    updated_at: Option<Timestamp>,
    created_at: Option<Timestamp>,
    /// Unknown without a shown row, and never zero then.
    revision: Option<u64>,
    /// Cursor for older messages.
    older: Option<u64>,
    /// Cursor for the next read of new events.
    follow: Option<u64>,
}

/// One host preview. It is sent at most once.
struct Proposal {
    handle: String,
    item: Item,
    change: Change,
    request_id: String,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
    sharing: NonZeroU64,
}

struct Requested {
    proposal: Proposal,
    recorded_at: Timestamp,
}

impl Proposal {
    /// Always the same bytes for the same confirmation.
    fn wire(&self) -> Call {
        Call::Apply {
            change: self.change.clone(),
            request_id: self.request_id.clone(),
            review: self.review.clone(),
            review_until: self.review_until,
        }
    }

    fn lasts(&self) -> bool {
        self.until > Instant::now() && self.review_until > Timestamp::now()
    }

    fn operation(&self) -> Step {
        match self.change {
            Change::Steer { .. } => Step::Steer,
            Change::Cancel { .. } => Step::Cancel,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Steer,
    Cancel,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Rights {},
    List {
        more: bool,
    },
    Open {
        item: String,
    },
    History {
        older: bool,
    },
    /// One read. The page decides about the next one.
    Follow {},
    Notices {
        more: bool,
    },
    Preview {
        operation: Step,
        text: Option<String>,
    },
    Apply {
        review: String,
    },
    Check {},
}

impl State {
    fn rights(&self) -> &[Grant] {
        match &self.known {
            Some(known) => &known.rights,
            None => &[],
        }
    }

    fn learn(&mut self, reply: &Reply) {
        if matches!(reply.result, Outcome::Unsupported {}) {
            self.absent = true;
            self.known = None;
        } else {
            self.known = Some(Known {
                grant: reply.grant_revision,
                sharing: reply.sharing_revision,
                rights: reply.rights.clone(),
            });
        }
    }

    /// Whether a change still belongs to the same grant and the same release.
    fn binds(&self, proposal: &Proposal) -> bool {
        self.known
            .as_ref()
            .is_some_and(|known| known.grant == proposal.grant && known.sharing == proposal.sharing)
    }

    fn find(&self, handle: &str) -> Option<Item> {
        self.items
            .iter()
            .find(|item| item.handle == handle)
            .cloned()
    }

    /// The same chat keeps its handle, so an earlier page can still open it.
    fn item(&mut self, session: &SessionId, handle: String) -> &mut Item {
        let index = self
            .items
            .iter()
            .position(|item| item.session == *session)
            .unwrap_or_else(|| {
                self.items.push(Item {
                    handle,
                    session: session.clone(),
                    offset: 0,
                    name: None,
                });
                self.items.len() - 1
            });
        &mut self.items[index]
    }

    /// The handle of a listed chat with its current name.
    fn listed(&mut self, row: &Row, offset: u16, handle: String) -> Item {
        let item = self.item(&row.session, handle);
        item.offset = offset;
        item.name.clone_from(&row.name);
        item.clone()
    }

    /// Before a change is sent nothing remains that could send it again.
    fn sending(&mut self) {
        self.opened = None;
        self.proposal = None;
        self.open = None;
    }

    /// Only a requested change can be checked. Any other answer is final.
    fn settle(&mut self, proposal: Proposal, receipt: &Receipt) -> Value {
        let open = receipt.state == Done::Requested;
        let shown = show_receipt(
            &proposal,
            receipt.state,
            receipt.recorded_at,
            open && proposal.lasts(),
        );
        self.open = open.then_some(Requested {
            proposal,
            recorded_at: receipt.recorded_at,
        });
        shown
    }

    /// The last received receipt once more. It is still true.
    fn pending(&self) -> Value {
        self.open.as_ref().map_or_else(
            || status("changed"),
            |open| {
                show_receipt(
                    &open.proposal,
                    Done::Requested,
                    open.recorded_at,
                    open.proposal.lasts() && self.binds(&open.proposal),
                )
            },
        )
    }
}

fn granted(rights: &[Grant], right: Right) -> Option<&Scope> {
    rights
        .iter()
        .find(|grant| grant.right == right)
        .map(|grant| &grant.scope)
}

/// Each right counts only for itself and only inside its own scope.
fn permits(rights: &[Grant], right: Right, session: &SessionId) -> bool {
    granted(rights, right).is_some_and(|scope| scope.covers(session))
}

fn opens(rights: &[Grant], session: &SessionId) -> bool {
    OPENING
        .into_iter()
        .any(|right| permits(rights, right, session))
}

/// A closed or interrupted chat takes no instruction. The host decides about
/// a state that it did not report.
fn can_steer(rights: &[Grant], opened: &Opened) -> bool {
    permits(rights, Right::Steer, &opened.item.session)
        && !matches!(
            opened.state,
            Some(ChatState::Closed | ChatState::Interrupted)
        )
}

/// The host never stops a chat that waits for an approval, because this would
/// drop the approval.
fn can_cancel(rights: &[Grant], opened: &Opened) -> bool {
    permits(rights, Right::Cancel, &opened.item.session)
        && matches!(
            opened.state,
            None | Some(
                ChatState::Running
                    | ChatState::WaitingForChild
                    | ChatState::Queued
                    | ChatState::Unknown
            )
        )
}

/// Only the kinds. Their scopes and their reported ends stay here, because
/// such an end is no end of the permission.
fn show_rights(rights: &[Grant]) -> Value {
    let has = |right| granted(rights, right).is_some();
    json!({
        "observe":has(Right::ObserveMetadata), "history":has(Right::ReadHistory),
        "follow":has(Right::Follow), "notices":has(Right::ApprovalNotices),
        "steer":has(Right::Steer), "cancel":has(Right::Cancel),
    })
}

/// Unasked it is a candidate. Without any right it is no longer offered.
fn available(session: &Session) -> bool {
    let Some(grant) = &session.permissions else {
        return false;
    };
    let state = &session.sessions;
    !state.absent
        && state
            .known
            .as_ref()
            .is_none_or(|known| known.grant != grant.grant_revision || !known.rights.is_empty())
        && [
            Capability::Discover,
            Capability::ReadConversation,
            Capability::SendMessage,
        ]
        .iter()
        .all(|right| grant.capabilities.contains(right))
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    _access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(handle(session, home, operation))
}

async fn handle(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    // Any further step ends an earlier preview, even an unreadable one.
    let proposal = session.sessions.proposal.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    let grant = grant_revision(session)?;
    if session
        .sessions
        .known
        .as_ref()
        .is_some_and(|known| known.grant != grant)
    {
        session.sessions = State::default();
    }
    let mut value = answer(session, home, operation, proposal).await?;
    value["rights"] = match &session.sessions.known {
        Some(known) => show_rights(&known.rights),
        None => Value::Null,
    };
    Ok(value)
}

async fn answer(
    session: &mut Session,
    home: &Path,
    operation: Operation,
    proposal: Option<Proposal>,
) -> Result<Value> {
    // A read needs the current release. A confirmation never gets a new one.
    let confirms = matches!(operation, Operation::Apply { .. } | Operation::Check {});
    if matches!(operation, Operation::Rights {}) || (session.sessions.known.is_none() && !confirms)
    {
        match exchange(session, home, Call::Inspect {}, None).await? {
            Answer::Reply(..) if session.sessions.absent => return Ok(status("unavailable")),
            Answer::Reply(..) => {}
            Answer::Status(status) => return Ok(status),
        }
    }
    match operation {
        Operation::Rights {} => Ok(status("rights")),
        Operation::List { more } => list(session, home, more).await,
        Operation::Open { item } => {
            let item = session.sessions.find(&item).ok_or(Failure::Invalid)?;
            open(session, home, item, false).await
        }
        Operation::History { older } => history(session, home, older).await,
        Operation::Follow {} => follow(session, home).await,
        Operation::Notices { more } => notices(session, home, more).await,
        Operation::Preview { operation, text } => preview(session, home, operation, text).await,
        Operation::Apply { review } => {
            let proposal = proposal
                .filter(|proposal| proposal.handle == review)
                .ok_or(Failure::Review)?;
            apply(session, home, proposal).await
        }
        Operation::Check {} => check(session, home).await,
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

/// One exchange. After a sent confirmation only a busy host proves that
/// nothing was done, and only for its first request.
async fn exchange(
    session: &mut Session,
    home: &Path,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let writing = action.writes();
    let inspecting = matches!(action, Call::Inspect {});
    let sharing_revision = match (&session.sessions.known, inspecting) {
        (_, true) => None,
        (Some(known), false) => Some(known.sharing),
        (None, false) => return Ok(Answer::Status(status("changed"))),
    };
    let view = session.selection.presentation().ok_or(Failure::Changed)?;
    let request = Request {
        instance: view.instance.clone(),
        definition: view.definition.clone(),
        config_revision: view.config_revision,
        grant_revision: grant,
        sharing_revision,
        node: view.instance.coordinator.node.clone(),
        action,
    };
    // An unusable text is refused here and never reaches the host.
    request.validate().map_err(|_| Failure::Invalid)?;
    let start = Instant::now();
    let lease = lease(session, start)?;
    let until = limit.map_or(lease, |limit| limit.min(lease));
    if !current(session, home, until) {
        return Err(Failure::Expired);
    }
    let result = session
        .client
        .session_control_if_current(
            &session.selection,
            grant,
            sharing_revision,
            request.node,
            request.action,
            || current(session, home, until),
        )
        .await;
    let reply = match result.map_err(Failure::from) {
        Ok(reply) => reply,
        Err(Failure::Busy) => {
            let name = if writing { "not_taken" } else { "busy" };
            return Ok(Answer::Status(status(name)));
        }
        Err(_) if writing => return Ok(Answer::Status(status("uncertain"))),
        Err(failure @ (Failure::Denied | Failure::Unsupported | Failure::Invalid)) => {
            // A withdrawn grant still ends the login here.
            session.refresh_permissions().await?;
            // The release may have changed, so the next step asks for it.
            session.sessions.known = None;
            session.sessions.absent = inspecting
                && !matches!(failure, Failure::Invalid)
                && grant_revision(session)? == grant;
            return Ok(Answer::Status(status("unavailable")));
        }
        Err(failure) => return Err(failure),
    };
    if reply.grant_revision != grant {
        return Ok(Answer::Status(status(if writing {
            "uncertain"
        } else {
            "changed"
        })));
    }
    session.sessions.learn(&reply);
    Ok(Answer::Reply(Box::new(reply), start))
}

/// End of the answer on this device.
fn deadline(
    session: &Session,
    reply: &Reply,
    expires: Timestamp,
    start: Instant,
) -> Result<Instant> {
    // A late answer closes this page only, never the login.
    let until = grant_deadline(start, reply.checked_at, expires)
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

/// An answer without the requested content. Nothing was changed.
fn refused(result: &Outcome) -> Result<Value> {
    match result {
        Outcome::NotGranted { .. } => Ok(status("refused")),
        Outcome::Unsupported {} => Ok(status("unavailable")),
        _ => Err(Failure::Page),
    }
}

/// One page of the chats. Without the right to see them, only the chosen ones
/// of the other rights can be named.
async fn list(session: &mut Session, home: &Path, more: bool) -> Result<Value> {
    session.sessions.opened = None;
    let next = session.sessions.next_offset.take();
    let offset = match (more, next) {
        (false, _) => 0,
        (true, Some(offset)) => offset,
        (true, None) => return Ok(status("changed")),
    };
    let listed = granted(session.sessions.rights(), Right::ObserveMetadata).is_some();
    let action = if listed {
        Call::List { offset }
    } else {
        Call::Inspect {}
    };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let mut shown = Vec::new();
    match &reply.result {
        Outcome::Sessions { rows, next_offset } => {
            session.sessions.next_offset = *next_offset;
            for row in rows {
                let item = session.sessions.listed(row, offset, token()?);
                shown.push(show_row(&item, Some(row)));
            }
        }
        Outcome::Rights {} => {
            for chat in chosen(&reply.rights) {
                let item = session.sessions.item(chat, token()?).clone();
                shown.push(show_row(&item, None));
            }
        }
        other => return refused(other),
    }
    let every = !listed
        && OPENING
            .into_iter()
            .any(|right| matches!(granted(&reply.rights, right), Some(Scope::All {})));
    Ok(json!({
        "status":"chats", "valid_ms":millis(until), "rows":shown,
        "more":session.sessions.next_offset.is_some(), "listed":listed, "every":every,
    }))
}

/// The chats that the scopes of the other rights name.
fn chosen(rights: &[Grant]) -> Vec<&SessionId> {
    let mut found = Vec::new();
    for right in OPENING {
        if let Some(Scope::Selected { sessions }) = granted(rights, right) {
            for session in sessions {
                if !found.contains(&session) {
                    found.push(session);
                }
            }
        }
    }
    found
}

/// The current row of one chat. Err holds a final display.
async fn find(
    session: &mut Session,
    home: &Path,
    item: &Item,
) -> Result<std::result::Result<(Row, Reply, Instant), Value>> {
    let mut offsets = vec![item.offset, 0, SECOND_PAGE];
    offsets.dedup();
    if item.offset == SECOND_PAGE {
        offsets.pop();
    }
    for offset in offsets {
        let action = Call::List { offset };
        let (reply, start) = match exchange(session, home, action, None).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Status(status) => return Ok(Err(status)),
        };
        let Outcome::Sessions { rows, next_offset } = &reply.result else {
            return refused(&reply.result).map(Err);
        };
        if let Some(row) = rows.iter().find(|row| row.session == item.session).cloned() {
            session.sessions.listed(&row, offset, token()?);
            return Ok(Ok((row, reply, start)));
        }
        // A first page without a successor holds every chat.
        if offset == 0 && next_offset.is_none() {
            break;
        }
    }
    Ok(Err(status("gone")))
}

/// One chat with everything this device may see and do. `conflict` says that
/// a change was refused because the chat was no longer as shown.
async fn open(session: &mut Session, home: &Path, mut item: Item, conflict: bool) -> Result<Value> {
    session.sessions.opened = None;
    if !opens(session.sessions.rights(), &item.session) {
        return Ok(status("refused"));
    }
    let mut last = None;
    let mut row = None;
    if permits(
        session.sessions.rights(),
        Right::ObserveMetadata,
        &item.session,
    ) {
        match find(session, home, &item).await? {
            Ok((found, reply, start)) => {
                item.name.clone_from(&found.name);
                row = Some(found);
                last = Some((reply, start));
            }
            Err(status) => return Ok(status),
        }
    }
    let mut opened = Opened {
        state: row.as_ref().map(|row| row.state),
        updated_at: row.as_ref().map(|row| row.updated_at),
        created_at: row.as_ref().and_then(|row| row.created_at),
        revision: row.as_ref().map(|row| row.revision),
        older: None,
        follow: None,
        item,
    };
    let mut messages = None;
    if permits(
        session.sessions.rights(),
        Right::ReadHistory,
        &opened.item.session,
    ) {
        let action = Call::History {
            session: opened.item.session.clone(),
            before: None,
        };
        match exchange(session, home, action, None).await {
            Ok(Answer::Reply(reply, start)) => {
                if let Outcome::History { rows, next, .. } = &reply.result {
                    messages = Some(show_messages(rows));
                    opened.older = *next;
                    opened.follow = Some(rows.first().map_or(0, |row| row.sequence));
                }
                last = Some((*reply, start));
            }
            // A chat at work must still be shown, or it could not be stopped.
            Ok(Answer::Status(_)) | Err(Failure::Offline) => {}
            Err(failure) => return Err(failure),
        }
    }
    let (reply, start) = match last {
        Some(last) => last,
        None => match exchange(session, home, Call::Inspect {}, None).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Status(status) => return Ok(status),
        },
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let mut data = show_chat(&opened, session.sessions.rights(), "open", messages);
    data["valid_ms"] = json!(millis(until));
    data["conflict"] = json!(conflict);
    session.sessions.opened = Some(opened);
    Ok(data)
}

/// Shows the chat again after the host has refused a change as a whole.
async fn reopen(session: &mut Session, home: &Path, item: Item) -> Result<Value> {
    match open(session, home, item, true).await {
        Ok(value) if value["status"] == "chat" || value["status"] == "gone" => Ok(value),
        // A withdrawn grant still ends the login here.
        Err(failure @ (Failure::Denied | Failure::Expired | Failure::Login)) => Err(failure),
        _ => Ok(status("changed")),
    }
}

/// The newest messages, or those before the oldest shown one.
async fn history(session: &mut Session, home: &Path, older: bool) -> Result<Value> {
    let Some(mut opened) = session.sessions.opened.clone() else {
        return Ok(status("changed"));
    };
    let before = opened.older;
    if older && before.is_none() {
        return Ok(status("changed"));
    }
    let action = Call::History {
        session: opened.item.session.clone(),
        before: before.filter(|_| older),
    };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::History { rows, next, .. } = &reply.result else {
        return refused(&reply.result);
    };
    opened.older = *next;
    if !older {
        opened.follow = Some(rows.first().map_or(0, |row| row.sequence));
    }
    let messages = Some(show_messages(rows));
    let mut data = show_chat(&opened, &reply.rights, "page", messages);
    data["valid_ms"] = json!(millis(until));
    session.sessions.opened = Some(opened);
    Ok(data)
}

/// Exactly one read of what is new.
async fn follow(session: &mut Session, home: &Path) -> Result<Value> {
    let Some(mut opened) = session.sessions.opened.clone() else {
        return Ok(status("changed"));
    };
    let chat = opened.item.session.clone();
    // Without a start the newest messages come first. What is older is
    // nothing new.
    if opened.follow.is_none() && permits(session.sessions.rights(), Right::ReadHistory, &chat) {
        return history(session, home, false).await;
    }
    let action = Call::Follow {
        session: chat,
        after: opened.follow.unwrap_or(0),
    };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::Followed {
        rows,
        next,
        ended,
        state,
        state_at,
        ..
    } = &reply.result
    else {
        return refused(&reply.result);
    };
    opened.follow = Some(*next);
    // The revision belongs to the state that was shown with it.
    if opened.state != *state || opened.updated_at != *state_at {
        opened.revision = None;
    }
    opened.state = *state;
    opened.updated_at = *state_at;
    let events = Some(rows.iter().map(show_event).collect());
    let mut data = show_chat(&opened, &reply.rights, "follow", events);
    data["valid_ms"] = json!(millis(until));
    data["ended"] = json!(ended);
    session.sessions.opened = Some(opened);
    Ok(data)
}

/// Which chats wait for an approval. No answer here can be used for one.
async fn notices(session: &mut Session, home: &Path, more: bool) -> Result<Value> {
    let next = session.sessions.notices_next.take();
    let offset = match (more, next) {
        (false, _) => 0,
        (true, Some(offset)) => offset,
        (true, None) => return Ok(status("changed")),
    };
    let action = Call::Notices { offset };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::Notices { rows, next_offset } = &reply.result else {
        return refused(&reply.result);
    };
    session.sessions.notices_next = *next_offset;
    let mut shown = Vec::new();
    for row in rows {
        let item = session.sessions.item(&row.session, token()?).clone();
        shown.push(show_notice(&item, &reply.rights, row));
    }
    Ok(json!({
        "status":"notices", "valid_ms":millis(until), "rows":shown,
        "more":next_offset.is_some(),
    }))
}

/// The exact change of the opened chat at one revision.
fn change(opened: &Opened, operation: Step, text: Option<String>, expected: u64) -> Result<Change> {
    let session = opened.item.session.clone();
    match (operation, text) {
        (Step::Steer, Some(text)) => Ok(Change::Steer {
            session,
            expected,
            text,
        }),
        (Step::Cancel, None) => Ok(Change::Cancel { session, expected }),
        _ => Err(Failure::Invalid),
    }
}

async fn preview(
    session: &mut Session,
    home: &Path,
    operation: Step,
    text: Option<String>,
) -> Result<Value> {
    let Some(opened) = session.sessions.opened.clone() else {
        return Ok(status("changed"));
    };
    let rights = session.sessions.rights();
    let possible = match operation {
        Step::Steer => can_steer(rights, &opened),
        Step::Cancel => can_cancel(rights, &opened),
    };
    if !possible {
        return Ok(status("refused"));
    }
    // A preview never acts. For an unknown revision the first one only asks
    // for the current one.
    let mut expected = opened.revision.unwrap_or(1);
    let mut asking = opened.revision.is_none();
    let (reply, start, change) = loop {
        let change = change(&opened, operation, text.clone(), expected)?;
        let action = Call::Preview {
            change: change.clone(),
        };
        let (reply, start) = match exchange(session, home, action, None).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Status(status) => return Ok(status),
        };
        match &reply.result {
            Outcome::Conflict {
                current_revision: Some(current),
            } if asking => {
                expected = *current;
                asking = false;
            }
            _ => break (reply, start, change),
        }
    };
    let Outcome::Review {
        review,
        review_until,
    } = &reply.result
    else {
        return unchanged(session, home, opened.item, &reply.result).await;
    };
    let until = deadline(session, &reply, *review_until, start)?;
    let proposal = Proposal {
        handle: token()?,
        item: opened.item,
        change,
        request_id: token()?,
        review: review.clone(),
        review_until: *review_until,
        until,
        grant: reply.grant_revision,
        sharing: reply.sharing_revision,
    };
    let data = show_review(&proposal);
    session.sessions.proposal = Some(proposal);
    Ok(data)
}

/// The host has refused the change as a whole, so nothing was done.
async fn unchanged(
    session: &mut Session,
    home: &Path,
    item: Item,
    result: &Outcome,
) -> Result<Value> {
    match result {
        Outcome::Conflict {
            current_revision: Some(_),
        } => reopen(session, home, item).await,
        Outcome::Conflict {
            current_revision: None,
        } => {
            session.sessions.opened = None;
            Ok(status("gone"))
        }
        other => refused(other),
    }
}

/// Sends the change exactly once.
async fn apply(session: &mut Session, home: &Path, proposal: Proposal) -> Result<Value> {
    if !session.sessions.binds(&proposal) {
        return Ok(status("changed"));
    }
    if !proposal.lasts() {
        return Ok(with_item(status("review_ended"), &proposal.item));
    }
    // Whatever happens next, a further change needs a current view.
    session.sessions.sending();
    let action = proposal.wire();
    let reply = match exchange(session, home, action, Some(proposal.until)).await? {
        Answer::Reply(reply, _) => *reply,
        Answer::Status(status) => return Ok(with_item(status, &proposal.item)),
    };
    match &reply.result {
        Outcome::Applied { receipt } => Ok(session.sessions.settle(proposal, receipt)),
        result @ (Outcome::Conflict { .. }
        | Outcome::NotGranted { .. }
        | Outcome::Unsupported {}) => unchanged(session, home, proposal.item, result).await,
        // An unexpected answer to a sent change proves nothing.
        _ => Ok(with_item(status("uncertain"), &proposal.item)),
    }
}

/// Reads what became of a requested change. The host has recorded it, so the
/// identical request only returns its receipt. Without a new receipt the last
/// one stays true.
async fn check(session: &mut Session, home: &Path) -> Result<Value> {
    let ready = session
        .sessions
        .open
        .as_ref()
        .filter(|open| open.proposal.lasts() && session.sessions.binds(&open.proposal))
        .map(|open| (open.proposal.wire(), open.proposal.until));
    let Some((action, until)) = ready else {
        return Ok(session.sessions.pending());
    };
    if let Ok(Answer::Reply(reply, _)) = exchange(session, home, action, Some(until)).await
        && let Outcome::Applied { receipt } = &reply.result
        && let Some(open) = session.sessions.open.take()
    {
        return Ok(session.sessions.settle(open.proposal, receipt));
    }
    Ok(session.sessions.pending())
}

/// The name of a chat. Only without a name is its ID shown.
fn with_item(mut value: Value, item: &Item) -> Value {
    value["item"] = json!(item.handle);
    value["name"] = json!(item.name);
    value["id"] = match item.name {
        Some(_) => Value::Null,
        None => json!(item.session.as_str()),
    };
    value
}

fn show_row(item: &Item, row: Option<&Row>) -> Value {
    with_item(
        json!({
            "state":row.map(|row| row.state),
            "updated_at":row.map(|row| row.updated_at.to_string()),
        }),
        item,
    )
}

/// The handle is missing if this device may not open the chat.
fn show_notice(item: &Item, rights: &[Grant], notice: &Notice) -> Value {
    let mut value = with_item(
        json!({"requested_at":notice.requested_at.to_string()}),
        item,
    );
    if !opens(rights, &item.session) {
        value["item"] = Value::Null;
    }
    value
}

/// Numbers are text, because JavaScript would round them.
fn show_message(message: &Message) -> Value {
    json!({
        "kind":"message", "sequence":message.sequence.to_string(),
        "at":message.at.map(|at| at.to_string()), "role":message.role,
        "text":message.text, "truncated":message.truncated,
    })
}

fn show_event(event: &Event) -> Value {
    match event {
        Event::State {
            sequence,
            at,
            state,
        } => json!({
            "kind":"state", "sequence":sequence.to_string(), "at":at.to_string(), "state":state,
        }),
        Event::Message { message } => show_message(message),
    }
}

/// The host sends the newest message first. A person reads from the oldest.
fn show_messages(rows: &[Message]) -> Vec<Value> {
    rows.iter().rev().map(show_message).collect()
}

/// Only what is possible and permitted is offered. `messages` is null if they
/// could not be read or are not shared.
fn show_chat(opened: &Opened, rights: &[Grant], mode: &str, messages: Option<Vec<Value>>) -> Value {
    let session = &opened.item.session;
    with_item(
        json!({
            "status":"chat", "mode":mode, "state":opened.state,
            "updated_at":opened.updated_at.map(|at| at.to_string()),
            "created_at":opened.created_at.map(|at| at.to_string()),
            "can_steer":can_steer(rights, opened), "can_cancel":can_cancel(rights, opened),
            "can_history":permits(rights, Right::ReadHistory, session),
            "can_follow":permits(rights, Right::Follow, session),
            "messages":messages, "older":opened.older.is_some(),
            "ended":false, "conflict":false,
        }),
        &opened.item,
    )
}

fn show_review(proposal: &Proposal) -> Value {
    let text = match &proposal.change {
        Change::Steer { text, .. } => Some(text),
        Change::Cancel { .. } => None,
    };
    with_item(
        json!({
            "status":"review", "valid_ms":millis(proposal.until), "review":proposal.handle,
            "operation":proposal.operation(), "text":text,
        }),
        &proposal.item,
    )
}

fn show_receipt(
    proposal: &Proposal,
    outcome: Done,
    recorded_at: Timestamp,
    checkable: bool,
) -> Value {
    with_item(
        json!({
            "status":"receipt", "operation":proposal.operation(), "outcome":outcome,
            "recorded_at":recorded_at.to_string(), "checkable":checkable,
        }),
        &proposal.item,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn id(session: &str) -> TestResult<SessionId> {
        Ok(SessionId::try_from_str(session)?)
    }

    /// Every named right for exactly the chat `private-chat`.
    fn rights(rights: &[Right]) -> TestResult<Vec<Grant>> {
        rights
            .iter()
            .map(|right| {
                Ok(Grant {
                    right: *right,
                    revision: NonZeroU64::MIN,
                    scope: Scope::Selected {
                        sessions: vec![id("private-chat")?],
                    },
                    expires_at: "2031-02-03T04:05:06Z".parse()?,
                })
            })
            .collect()
    }

    fn opened(state: Option<ChatState>) -> TestResult<Opened> {
        Ok(Opened {
            item: Item {
                handle: "handle".into(),
                session: id("private-chat")?,
                offset: 0,
                name: Some("Build".into()),
            },
            state,
            updated_at: None,
            created_at: None,
            revision: Some(7),
            older: None,
            follow: None,
        })
    }

    fn proposal(operation: Step, text: Option<&str>) -> TestResult<Proposal> {
        let opened = opened(None)?;
        let change =
            change(&opened, operation, text.map(str::to_owned), 7).map_err(|_| "change")?;
        Ok(Proposal {
            handle: "review-handle".into(),
            item: opened.item,
            change,
            request_id: "private-request".into(),
            review: "private-review".into(),
            review_until: Timestamp::now().checked_add(jiff::SignedDuration::from_secs(60))?,
            until: Instant::now() + Duration::from_secs(60),
            grant: NonZeroU64::MIN,
            sharing: NonZeroU64::MIN,
        })
    }

    fn receipt(state: Done) -> TestResult<Receipt> {
        Ok(Receipt {
            request_id: "private-request".into(),
            session: id("private-chat")?,
            state,
            recorded_at: Timestamp::UNIX_EPOCH,
            replay: false,
        })
    }

    fn state() -> TestResult<State> {
        Ok(State {
            known: Some(Known {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                rights: rights(&OPENING)?,
            }),
            ..State::default()
        })
    }

    #[test]
    fn an_operation_never_carries_an_id_revision_or_host_token() {
        let read = |value| serde_json::from_value::<Operation>(value).is_ok();
        for accepted in [
            json!({"op":"rights"}),
            json!({"op":"list","more":false}),
            json!({"op":"open","item":"handle"}),
            json!({"op":"history","older":true}),
            json!({"op":"follow"}),
            json!({"op":"notices","more":true}),
            json!({"op":"preview","operation":"cancel","text":null}),
            json!({"op":"preview","operation":"steer","text":"Run the tests"}),
            json!({"op":"apply","review":"handle"}),
            json!({"op":"check"}),
        ] {
            assert!(read(accepted.clone()), "{accepted}");
            assert!(!(SLOT.needs_device)(&accepted));
        }
        for refused in [
            json!({"op":"list"}),
            json!({"op":"open","item":"handle","session":"s"}),
            json!({"op":"follow","after":4}),
            json!({"op":"notices","more":false,"answer":"approve"}),
            json!({"op":"preview","operation":"approve","text":null}),
            json!({"op":"preview","operation":"cancel","text":null,"expected":1}),
            json!({"op":"apply","review":"handle","request_id":"r"}),
            json!({"op":"check","request_id":"r"}),
            json!({"op":"approve"}),
        ] {
            assert!(!read(refused.clone()), "{refused}");
        }
    }

    #[test]
    fn rights_scope_and_state_decide_each_change() -> TestResult {
        let both = rights(&[Right::Steer, Right::Cancel])?;
        for (state, steer, cancel) in [
            (None, true, true),
            (Some(ChatState::Unknown), true, true),
            (Some(ChatState::Running), true, true),
            (Some(ChatState::Queued), true, true),
            (Some(ChatState::WaitingForChild), true, true),
            (Some(ChatState::WaitingForApproval), true, false),
            (Some(ChatState::Idle), true, false),
            (Some(ChatState::Failed), true, false),
            (Some(ChatState::Interrupted), false, false),
            (Some(ChatState::Closed), false, false),
        ] {
            let opened = opened(state)?;
            assert_eq!(can_steer(&both, &opened), steer, "{state:?}");
            assert_eq!(can_cancel(&both, &opened), cancel, "{state:?}");
        }
        let running = opened(Some(ChatState::Running))?;
        let steer = rights(&[Right::Steer])?;
        assert!(can_steer(&steer, &running) && !can_cancel(&steer, &running));
        let mut foreign = running;
        foreign.item.session = id("other-chat")?;
        assert!(!can_steer(&both, &foreign) && !can_cancel(&both, &foreign));
        assert!(!opens(&both, &foreign.item.session));
        assert!(!opens(
            &rights(&[Right::ApprovalNotices])?,
            &id("private-chat")?
        ));
        Ok(())
    }

    #[test]
    fn a_text_belongs_only_to_an_instruction() -> TestResult {
        let opened = opened(None)?;
        let build =
            |operation, text: Option<&str>| change(&opened, operation, text.map(str::to_owned), 7);
        assert!(matches!(
            build(Step::Cancel, None),
            Ok(Change::Cancel { session, expected: 7 }) if session.as_str() == "private-chat"
        ));
        assert!(matches!(
            build(Step::Steer, Some("Run the tests")),
            Ok(Change::Steer { text, expected: 7, .. }) if text == "Run the tests"
        ));
        assert!(build(Step::Steer, None).is_err());
        assert!(build(Step::Cancel, Some("Run the tests")).is_err());
        Ok(())
    }

    #[test]
    fn the_browser_sees_no_id_token_or_end_of_a_right() -> TestResult {
        let all = rights(&OPENING)?;
        let mut chat = opened(Some(ChatState::Running))?;
        let steer = proposal(Step::Steer, Some("Run the tests"))?;
        let review = show_review(&steer);
        assert_eq!(review["text"], json!("Run the tests"));
        for shown in [
            show_chat(&chat, &all, "open", None),
            show_row(&chat.item, None),
            show_rights(&all),
            show_receipt(&steer, Done::Requested, Timestamp::UNIX_EPOCH, true),
            review,
        ] {
            let text = shown.to_string();
            assert!(
                !text.contains("private") && !text.contains("2031"),
                "{text}"
            );
        }
        // A chat without a name can only be told apart by its ID.
        chat.item.name = None;
        let shown = show_row(&chat.item, None);
        assert!(shown["name"].is_null() && shown["state"].is_null());
        assert_eq!(shown["id"], json!("private-chat"));
        Ok(())
    }

    #[test]
    fn only_a_received_request_can_be_checked() -> TestResult {
        let mut state = state()?;
        let shown = state.settle(proposal(Step::Cancel, None)?, &receipt(Done::Requested)?);
        assert_eq!(shown["outcome"], json!("requested"));
        assert_eq!(shown["checkable"], json!(true));
        assert!(state.pending() == shown);

        // After another release the recorded request stays, without a check.
        if let Some(known) = &mut state.known {
            known.sharing = NonZeroU64::MAX;
        }
        assert_eq!(state.pending()["checkable"], json!(false));

        // The review has ended.
        if let Some(open) = &mut state.open {
            open.proposal.review_until = Timestamp::UNIX_EPOCH;
        }
        assert_eq!(state.pending()["outcome"], json!("requested"));
        assert_eq!(state.pending()["checkable"], json!(false));

        for (step, text, outcome) in [
            (Step::Cancel, None, Done::Ended),
            (Step::Cancel, None, Done::AlreadyEnded),
            (Step::Cancel, None, Done::OutcomeUnknown),
            (Step::Steer, Some("Run the tests"), Done::Accepted),
        ] {
            let shown = state.settle(proposal(step, text)?, &receipt(outcome)?);
            assert_eq!(shown["checkable"], json!(false), "{outcome:?}");
            assert!(state.open.is_none(), "{outcome:?}");
        }
        Ok(())
    }

    #[test]
    fn a_missing_answer_leaves_nothing_to_send_again() -> TestResult {
        let mut state = state()?;
        state.opened = Some(opened(None)?);
        state.proposal = Some(proposal(Step::Cancel, None)?);
        state.settle(proposal(Step::Cancel, None)?, &receipt(Done::Requested)?);
        state.sending();
        assert!(state.opened.is_none() && state.proposal.is_none() && state.open.is_none());
        assert_eq!(state.pending()["status"], json!("changed"));
        Ok(())
    }

    #[test]
    fn a_confirmation_always_repeats_the_same_request() -> TestResult {
        let proposal = proposal(Step::Steer, Some("Run the tests"))?;
        assert!(proposal.wire() == proposal.wire());
        assert!(proposal.wire().writes());
        Ok(())
    }

    #[test]
    fn a_chat_keeps_its_handle() -> TestResult {
        let mut state = State::default();
        let first = state.item(&id("a")?, "one".into()).handle.clone();
        let other = state.item(&id("b")?, "two".into()).handle.clone();
        let again = state.item(&id("a")?, "three".into()).handle.clone();
        assert_eq!((first.as_str(), other.as_str()), ("one", "two"));
        assert_eq!(first, again);
        assert!(state.find("two").is_some() && state.find("three").is_none());
        Ok(())
    }

    #[test]
    fn a_refusal_changes_nothing_and_is_no_receipt() {
        let right = Right::Steer;
        assert!(
            refused(&Outcome::NotGranted { right }).is_ok_and(|value| value["status"] == "refused")
        );
        assert!(
            refused(&Outcome::Unsupported {}).is_ok_and(|value| value["status"] == "unavailable")
        );
        assert!(refused(&Outcome::Rights {}).is_err());
    }
}
