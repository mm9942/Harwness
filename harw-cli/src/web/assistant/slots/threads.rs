//! Separate conversations with one assistant. The page names a conversation
//! only by an ID from the last list, and never sends a revision or a review.
//! A change is previewed, confirmed and sent once. Without an answer it stays
//! uncertain, and only the list is read again.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantThreadChange, AssistantThreadId, AssistantThreadRefusal, AssistantThreadRow,
    AssistantThreadsAction as Call, AssistantThreadsReply as Reply,
    AssistantThreadsRequest as Request, AssistantThreadsResult as Outcome, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError, ThreadId,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session,
    conversation::{Chat, Review, Threads},
    grant_deadline, token,
};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |_| false,
    run,
};

/// Pages of one list. A longer one is not shown in part.
const PAGES: usize = 9;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    /// Null is the main conversation.
    Switch {
        thread: Option<String>,
    },
    Preview {
        change: Change,
    },
    Apply {
        review: String,
    },
    /// Removes the receipt that the host cannot confirm. Nothing is sent.
    Acknowledge {},
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Create { name: String },
    Rename { thread: String, name: String },
    Archive { thread: String },
    Restore { thread: String },
}

/// Why a list was not read.
enum Stop {
    /// The host has no such function.
    Missing,
    Unavailable,
}

fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [Capability::Discover, Capability::ReadConversation]
            .iter()
            .all(|right| grant.capabilities.contains(right))
    }) && offered(&session.chat.threads)
}

/// Unknown is worth a question. Only an answered refusal hides the function.
fn offered(threads: &Threads) -> bool {
    threads.offered != Some(false)
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(visit(session, home, operation))
}

async fn visit(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    let operation = serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    // Every other operation gives up an open confirmation.
    let review = session.chat.threads.review.take();
    match operation {
        Operation::Open {} => open(session, home, grant).await,
        Operation::Switch { thread } => {
            let thread = match thread {
                Some(id) => Some(open_row(&session.chat.threads, &id)?),
                None => None,
            };
            switch(session, home, grant, thread).await
        }
        Operation::Preview { change } => preview(session, home, grant, change).await,
        Operation::Apply { review: handle } => {
            let review = confirmed(review, &handle)?;
            apply(session, home, grant, review).await
        }
        Operation::Acknowledge {} => {
            session.chat.acknowledge()?;
            Ok(view(&session.chat, Some("acknowledged")))
        }
    }
}

/// One exchange. It is never repeated here.
async fn exchange(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    call: Call,
) -> std::result::Result<Reply, SdkError> {
    session
        .client
        .threads_if_current(&session.selection, grant, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await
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

/// Reads the whole list, one page after the other. Only a complete list
/// replaces the former one. Returns the last conversation of this device.
async fn list(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
) -> std::result::Result<Option<AssistantThreadId>, Stop> {
    let mut active = None;
    let mut rows: Vec<AssistantThreadRow> = Vec::new();
    let mut expected = None;
    let mut offset = 0;
    let mut again = true;
    let mut left = PAGES;
    while left > 0 {
        left -= 1;
        let call = Call::List {
            archived: true,
            offset,
            expected,
        };
        let reply = exchange(session, home, grant, call)
            .await
            .map_err(|error| {
                if missing(&error) {
                    Stop::Missing
                } else {
                    Stop::Unavailable
                }
            })?;
        match reply.result {
            Outcome::View {
                rows: page,
                next_offset,
                active: last,
            } => {
                if expected.is_none() {
                    expected = Some(reply.revision);
                    active = last;
                }
                for row in page {
                    if rows.iter().any(|known| known.thread == row.thread) {
                        return Err(Stop::Unavailable);
                    }
                    rows.push(row);
                }
                if let Some(next) = next_offset {
                    offset = next;
                    continue;
                }
                adopt(&mut session.chat, rows, reply.writable);
                return Ok(active);
            }
            // The list changed between two pages. It is read once more.
            Outcome::Conflict {} if again => {
                again = false;
                rows.clear();
                (expected, offset, left) = (None, 0, PAGES);
            }
            _ => return Err(Stop::Unavailable),
        }
    }
    Err(Stop::Unavailable)
}

fn adopt(chat: &mut Chat, rows: Vec<AssistantThreadRow>, writable: bool) {
    chat.threads.offered = Some(true);
    chat.threads.writable = writable;
    chat.threads.rows = rows;
    leave_unlisted(chat);
}

/// A conversation that is no longer listed cannot stay on display.
fn leave_unlisted(chat: &mut Chat) {
    let unlisted = chat
        .thread()
        .is_some_and(|thread| listed(&chat.threads, thread.as_str()).is_err());
    if unlisted {
        chat.enter(None);
    }
}

/// The answer without a fresh list. A page that was loaded again must still
/// learn which conversation is on display.
fn unavailable(chat: &mut Chat) -> Value {
    leave_unlisted(chat);
    if chat.threads.rows.is_empty() {
        json!({"status":"unavailable"})
    } else {
        view(chat, Some("unavailable"))
    }
}

/// The page goes on with the main conversation, as with an older host.
fn withdraw(chat: &mut Chat) -> Value {
    chat.threads = Threads {
        offered: Some(false),
        ..Threads::default()
    };
    chat.enter(None);
    json!({"status":"unsupported"})
}

async fn open(session: &mut Session, home: &Path, grant: NonZeroU64) -> Result<Value> {
    let named = session.chat.thread().is_some();
    match list(session, home, grant).await {
        Ok(active) => {
            // Once per login. An open receipt keeps its conversation.
            if !session.chat.threads.opened {
                session.chat.threads.opened = true;
                if !session.chat.pending()
                    && let Some(active) = active
                    && let Ok(thread) = open_row(&session.chat.threads, active.as_str())
                {
                    session.chat.enter(Some(thread));
                }
            }
            let gone = named && session.chat.thread().is_none();
            Ok(view(&session.chat, gone.then_some("gone")))
        }
        Err(Stop::Missing) => Ok(withdraw(&mut session.chat)),
        Err(Stop::Unavailable) => {
            // A withdrawn grant ends the view here. Anything else must not:
            // the main conversation needs no list.
            session.refresh_permissions().await?;
            Ok(unavailable(&mut session.chat))
        }
    }
}

/// The outcome counts more than a fresh list. Without one the former rows
/// stay on display.
async fn relist(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    outcome: &str,
) -> Result<Value> {
    if list(session, home, grant).await.is_err() {
        session.refresh_permissions().await?;
    }
    Ok(view(&session.chat, Some(outcome)))
}

async fn switch(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    thread: Option<ThreadId>,
) -> Result<Value> {
    if session.chat.thread() == thread.as_ref() {
        return Ok(view(&session.chat, None));
    }
    let outcome = match remember(session, home, grant, thread.as_ref()).await? {
        Ok(reply) => match reply.result {
            Outcome::Selected { .. } => "switched",
            Outcome::Refused { reason } => {
                return relist(session, home, grant, refusal(reason)).await;
            }
            _ => "not_remembered",
        },
        Err(error) if missing(&error) => return Ok(withdraw(&mut session.chat)),
        Err(_) => {
            session.refresh_permissions().await?;
            "not_remembered"
        }
    };
    session.chat.enter(thread);
    Ok(view(&session.chat, Some(outcome)))
}

/// Moves only the pointer of this device. It is idempotent.
async fn remember(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    thread: Option<&ThreadId>,
) -> Result<std::result::Result<Reply, SdkError>> {
    let thread = thread
        .map(|thread| AssistantThreadId::parse(thread.as_str()))
        .transpose()
        .map_err(|_| Failure::Invalid)?;
    Ok(exchange(session, home, grant, Call::Select { thread }).await)
}

async fn preview(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    change: Change,
) -> Result<Value> {
    let change = resolve(&session.chat.threads, change)?;
    validate(session, grant, &change)?;
    if keeps_receipt(&session.chat, &change) {
        return Ok(view(&session.chat, Some("pending")));
    }
    let start = Instant::now();
    let call = Call::Preview {
        change: change.clone(),
    };
    let reply = match exchange(session, home, grant, call).await {
        Ok(reply) => reply,
        Err(error) if missing(&error) => return Ok(withdraw(&mut session.chat)),
        Err(_) => {
            session.refresh_permissions().await?;
            return Ok(unavailable(&mut session.chat));
        }
    };
    let (review, review_until) = match reply.result {
        Outcome::Review {
            review,
            review_until,
        } => (review, review_until),
        other => return relist(session, home, grant, refused(&other)).await,
    };
    let until = reply.expires_at.min(review_until);
    let Ok(until) = grant_deadline(start, reply.checked_at, until) else {
        return Ok(view(&session.chat, Some("expired")));
    };
    let until = until.min(session.grant_until.unwrap_or(session.expires));
    let left: Duration = until
        .min(session.expires)
        .saturating_duration_since(Instant::now());
    let handle = token()?;
    let mut value = view(&session.chat, None);
    value["review"] = json!({
        "review":handle, "valid_ms":left.as_millis(), "change":described(&change),
    });
    session.chat.threads.review = Some(Review {
        change,
        review,
        review_until,
        // Made once for this review and never again.
        request_id: token()?,
        handle,
        grant,
    });
    Ok(value)
}

async fn apply(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    review: Review,
) -> Result<Value> {
    if !current(&review, grant, Timestamp::now()) {
        return Ok(view(&session.chat, Some("expired")));
    }
    if keeps_receipt(&session.chat, &review.change) {
        return Ok(view(&session.chat, Some("pending")));
    }
    let call = Call::Apply {
        change: review.change.clone(),
        review: review.review,
        review_until: review.review_until,
        request_id: review.request_id,
    };
    let row = match exchange(session, home, grant, call).await {
        Ok(Reply {
            result: Outcome::Applied { row, .. },
            ..
        }) => row,
        Ok(reply) => return relist(session, home, grant, refused(&reply.result)).await,
        // Refused on this device before anything was sent.
        Err(SdkError::InvalidInput { .. }) => {
            return Ok(view(&session.chat, Some("expired")));
        }
        Err(_) => return relist(session, home, grant, "uncertain").await,
    };
    // The change is stored, so a late answer is still the truth.
    let thread = row.thread.as_ref().map(entry).transpose()?;
    let archived = row.archived;
    place(&mut session.chat.threads, row);
    let (outcome, next) = match &review.change {
        AssistantThreadChange::Create { .. } if archived => ("created", None),
        AssistantThreadChange::Create { .. } => ("created", Some(thread)),
        AssistantThreadChange::Rename { .. } => ("renamed", None),
        AssistantThreadChange::SetArchived { archived: true, .. } => {
            let shown = session.chat.thread() == thread.as_ref();
            ("archived_done", shown.then_some(None))
        }
        AssistantThreadChange::SetArchived { .. } => ("restored", None),
    };
    if let Some(next) = next {
        // Without an answer only the next login starts elsewhere.
        let _ = remember(session, home, grant, next.as_ref()).await?;
        session.chat.enter(next);
    }
    relist(session, home, grant, outcome).await
}

/// The conversation ID of a list entry for the transcript.
fn entry(thread: &AssistantThreadId) -> Result<ThreadId> {
    ThreadId::try_from_str(thread.as_str()).map_err(|_| Failure::Invalid)
}

fn listed<'a>(threads: &'a Threads, id: &str) -> Result<&'a AssistantThreadRow> {
    let mut rows = threads.rows.iter();
    rows.find(|row| {
        row.thread
            .as_ref()
            .is_some_and(|thread| thread.as_str() == id)
    })
    .ok_or(Failure::Invalid)
}

/// A listed conversation that takes messages.
fn open_row(threads: &Threads, id: &str) -> Result<ThreadId> {
    let row = listed(threads, id)?;
    let thread = row.thread.as_ref().filter(|_| !row.archived);
    entry(thread.ok_or(Failure::Invalid)?)
}

/// The revision always comes from the last list, never from the page.
fn resolve(threads: &Threads, change: Change) -> Result<AssistantThreadChange> {
    let row = |id: &str| -> Result<(AssistantThreadId, u64)> {
        let row = listed(threads, id)?;
        let thread = row.thread.clone().ok_or(Failure::Invalid)?;
        Ok((thread, row.revision))
    };
    let archive = |id: &str, archived: bool| -> Result<AssistantThreadChange> {
        let (thread, expected) = row(id)?;
        Ok(AssistantThreadChange::SetArchived {
            thread,
            expected,
            archived,
        })
    };
    match change {
        Change::Create { name } => Ok(AssistantThreadChange::Create { name }),
        Change::Rename { thread, name } => {
            let (thread, expected) = row(&thread)?;
            Ok(AssistantThreadChange::Rename {
                thread,
                expected,
                name,
            })
        }
        Change::Archive { thread } => archive(&thread, true),
        Change::Restore { thread } => archive(&thread, false),
    }
}

/// A wrong name must not look like a missing function.
fn validate(session: &Session, grant: NonZeroU64, change: &AssistantThreadChange) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    Request {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        action: Call::Preview {
            change: change.clone(),
        },
    }
    .validate()
    .map_err(|_| Failure::Invalid)
}

/// An archived conversation could no longer show its open receipt.
fn keeps_receipt(chat: &Chat, change: &AssistantThreadChange) -> bool {
    matches!(change, AssistantThreadChange::SetArchived { thread, archived: true, .. }
        if entry(thread).is_ok_and(|thread| chat.waits(Some(&thread))))
}

fn confirmed(review: Option<Review>, handle: &str) -> Result<Review> {
    review
        .filter(|review| review.handle == handle)
        .ok_or(Failure::Review)
}

fn current(review: &Review, grant: NonZeroU64, now: Timestamp) -> bool {
    review.grant == grant && now < review.review_until
}

fn place(threads: &mut Threads, row: AssistantThreadRow) {
    match threads
        .rows
        .iter_mut()
        .find(|known| known.thread == row.thread)
    {
        Some(known) => *known = row,
        None => threads.rows.push(row),
    }
}

fn refusal(reason: AssistantThreadRefusal) -> &'static str {
    match reason {
        AssistantThreadRefusal::TooMany => "too_many",
        AssistantThreadRefusal::Unknown => "gone",
        AssistantThreadRefusal::Archived => "archived",
    }
}

/// The answer to a preview or a change that stored nothing.
fn refused(result: &Outcome) -> &'static str {
    match result {
        Outcome::Refused { reason } => refusal(*reason),
        Outcome::Conflict {} => "changed",
        Outcome::Protected {} => "protected",
        _ => "uncertain",
    }
}

fn described(change: &AssistantThreadChange) -> Value {
    match change {
        AssistantThreadChange::Create { name } => json!({"kind":"create", "name":name}),
        AssistantThreadChange::Rename { thread, name, .. } => {
            json!({"kind":"rename", "thread":thread.as_str(), "name":name})
        }
        AssistantThreadChange::SetArchived {
            thread, archived, ..
        } => {
            let kind = if *archived { "archive" } else { "restore" };
            json!({"kind":kind, "thread":thread.as_str()})
        }
    }
}

/// Without a review. A new preview adds its own.
fn view(chat: &Chat, outcome: Option<&str>) -> Value {
    let rows: Vec<_> = chat
        .threads
        .rows
        .iter()
        .map(|row| {
            let thread = row.thread.as_ref().and_then(|thread| entry(thread).ok());
            json!({
                "thread":row.thread.as_ref().map(AssistantThreadId::as_str), "name":row.name,
                // Null means unknown.
                "created_at":row.created_at.map(|time| time.to_string()),
                "archived":row.archived, "pending":chat.waits(thread.as_ref()),
            })
        })
        .collect();
    json!({
        "status":"view", "writable":chat.threads.writable,
        "current":chat.thread().map(|thread| thread.as_str().to_owned()),
        "rows":rows, "outcome":outcome, "review":null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn rows() -> serde_json::Result<Vec<AssistantThreadRow>> {
        serde_json::from_value(json!([
            {"revision":0, "archived":false},
            {"thread":"house", "name":"House", "revision":4, "archived":false},
            {"thread":"old", "name":"Old", "revision":7, "archived":true},
        ]))
    }

    fn chat() -> serde_json::Result<Chat> {
        let mut chat = Chat::default();
        adopt(&mut chat, rows()?, true);
        Ok(chat)
    }

    fn operation(value: Value) -> bool {
        serde_json::from_value::<Operation>(value).is_ok()
    }

    #[test]
    fn operations_are_strict() {
        for valid in [
            json!({"op":"open"}),
            json!({"op":"switch","thread":null}),
            json!({"op":"switch","thread":"house"}),
            json!({"op":"preview","change":{"kind":"create","name":"House"}}),
            json!({"op":"preview","change":{"kind":"rename","thread":"house","name":"Home"}}),
            json!({"op":"apply","review":"handle"}),
            json!({"op":"acknowledge"}),
        ] {
            assert!(operation(valid));
        }
        for invalid in [
            json!({"op":"open","archived":true}),
            json!({"op":"switch","thread":"house","revision":4}),
            json!({"op":"preview","change":{"kind":"archive","thread":"house","expected":4}}),
            json!({"op":"preview","change":{"kind":"delete","thread":"house"}}),
            json!({"op":"apply"}),
            json!({"op":"acknowledge","thread":"house"}),
            Value::Null,
        ] {
            assert!(!operation(invalid));
        }
    }

    #[test]
    fn only_a_listed_conversation_is_opened_or_changed() -> TestResult {
        let chat = chat()?;
        assert!(open_row(&chat.threads, "house").is_ok());
        for wrong in ["old", "foreign", ""] {
            assert!(matches!(
                open_row(&chat.threads, wrong),
                Err(Failure::Invalid)
            ));
        }
        let rename = |thread: &str| Change::Rename {
            thread: thread.into(),
            name: "Home".into(),
        };
        assert!(matches!(
            resolve(&chat.threads, rename("foreign")),
            Err(Failure::Invalid)
        ));
        // The revision is that of this one row.
        assert!(matches!(
            resolve(&chat.threads, rename("house")),
            Ok(AssistantThreadChange::Rename { expected: 4, .. })
        ));
        assert!(matches!(
            resolve(
                &chat.threads,
                Change::Restore {
                    thread: "old".into()
                }
            ),
            Ok(AssistantThreadChange::SetArchived {
                expected: 7,
                archived: false,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn a_review_is_used_once_and_only_in_time() -> TestResult {
        let until: Timestamp = "2026-01-02T10:01:30Z".parse()?;
        let review = || Review {
            change: AssistantThreadChange::Create {
                name: "House".into(),
            },
            review: "ab".repeat(32),
            review_until: until,
            request_id: "request".into(),
            handle: "handle".into(),
            grant: NonZeroU64::MIN,
        };
        let mut chat = chat()?;
        chat.threads.review = Some(review());
        let taken = confirmed(chat.threads.review.take(), "handle");
        assert!(taken.is_ok());
        let again = confirmed(chat.threads.review.take(), "handle");
        assert!(matches!(again, Err(Failure::Review)));
        assert!(matches!(
            confirmed(Some(review()), "other"),
            Err(Failure::Review)
        ));
        let early = "2026-01-02T10:01:29Z".parse()?;
        assert!(current(&review(), NonZeroU64::MIN, early));
        assert!(!current(&review(), NonZeroU64::MIN, until));
        let newer = NonZeroU64::MIN.saturating_add(1);
        assert!(!current(&review(), newer, early));
        Ok(())
    }

    #[test]
    fn a_missing_function_hides_itself_and_shows_the_main_conversation() -> TestResult {
        let mut chat = chat()?;
        assert!(offered(&Threads::default()) && offered(&chat.threads));
        chat.enter(Some(ThreadId::try_from_str("house")?));
        assert_eq!(withdraw(&mut chat), json!({"status":"unsupported"}));
        assert!(!offered(&chat.threads));
        assert!(chat.thread().is_none() && chat.threads.rows.is_empty());
        Ok(())
    }

    #[test]
    fn a_lost_list_still_names_the_conversation_on_display() -> TestResult {
        let mut unknown = Chat::default();
        assert_eq!(unavailable(&mut unknown), json!({"status":"unavailable"}));
        let mut chat = chat()?;
        chat.enter(Some(ThreadId::try_from_str("house")?));
        let state = unavailable(&mut chat);
        assert_eq!(state["status"], json!("view"));
        assert_eq!(state["current"], json!("house"));
        assert_eq!(state["outcome"], json!("unavailable"));
        assert_eq!(state["rows"].as_array().map(Vec::len), Some(3));
        // The page refuses a view whose conversation is not in its list.
        chat.threads.forget(&ThreadId::try_from_str("house")?);
        assert_eq!(unavailable(&mut chat)["current"], Value::Null);
        assert!(chat.thread().is_none());
        // The other conversations can still be opened.
        assert_eq!(chat.threads.rows.len(), 2);
        assert!(chat.threads.rows.iter().any(|row| row.thread.is_none()));
        Ok(())
    }

    #[test]
    fn an_unlisted_conversation_leaves_the_display() -> TestResult {
        let mut chat = chat()?;
        chat.enter(Some(ThreadId::try_from_str("house")?));
        let state = view(&chat, None);
        assert_eq!(state["current"], json!("house"));
        assert_eq!(state["rows"][0]["thread"], Value::Null);
        assert_eq!(state["rows"][1]["created_at"], Value::Null);
        adopt(&mut chat, rows()?, false);
        assert!(chat.thread().is_some());
        let mut left = rows()?;
        left.remove(1);
        adopt(&mut chat, left, false);
        assert!(chat.thread().is_none());
        assert_eq!(view(&chat, None)["writable"], json!(false));
        Ok(())
    }
}
