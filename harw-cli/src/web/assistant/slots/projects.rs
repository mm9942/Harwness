//! The projects of one assistant that have their own memory. The page names a
//! project only by an ID from the last list and never sends a revision. Opening
//! is safe to repeat. An empty memory is started once and never replayed.
//! Nothing here creates a project or changes a setting.

use std::{num::NonZeroU64, path::Path, time::Instant};

use harw_protocol::project_memory::ProjectMemoryState;
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantProjectAction as Call, AssistantProjectRefusal as Refusal,
    AssistantProjectReply as Reply, AssistantProjectResult as Outcome, AssistantProjectRow as Row,
    RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError, ThreadId,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session,
    conversation::{Chat, Projects},
};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |_| false,
    run,
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List {},
    Open {
        project: String,
    },
    /// Back to the conversation from which the project was opened.
    Leave {},
    StartEmpty {
        project: String,
    },
    /// Removes a receipt that the host cannot confirm. Null means those of
    /// projects that are no longer listed. Nothing is sent.
    Acknowledge {
        project: Option<String>,
    },
}

/// Why a list was not read.
enum Stop {
    /// The host has no such function.
    Missing,
    Unavailable,
    TooMany,
}

/// What became of one request about a project.
enum Answer {
    Done,
    /// The host has no such function.
    Missing,
    /// The word for the page. The list is read again.
    Told(&'static str),
}

fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [Capability::Discover, Capability::ReadConversation]
            .iter()
            .all(|right| grant.capabilities.contains(right))
    }) && offered(&session.chat.projects)
}

/// Unknown is worth a question. Only an answered refusal hides the function.
fn offered(projects: &Projects) -> bool {
    projects.offered != Some(false)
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
    match operation {
        Operation::List {} => show(session, home, grant).await,
        Operation::Open { project } => open(session, home, grant, &project).await,
        Operation::Leave {} => {
            session.chat.leave_project();
            Ok(view(&session.chat, None))
        }
        Operation::StartEmpty { project } => start_empty(session, home, grant, &project).await,
        Operation::Acknowledge { project } => {
            acknowledge(&mut session.chat, project.as_deref())?;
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
        .project_if_current(&session.selection, grant, call, || {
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

async fn list(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
) -> std::result::Result<(), Stop> {
    match exchange(session, home, grant, Call::List {}).await {
        Ok(reply) => adopt(&mut session.chat, reply),
        Err(error) if missing(&error) => Err(Stop::Missing),
        Err(_) => Err(Stop::Unavailable),
    }
}

/// A refused list keeps the former rows. It never means that there are none.
fn adopt(chat: &mut Chat, reply: Reply) -> std::result::Result<(), Stop> {
    let stop = match reply.result {
        Outcome::View { rows } => {
            let unlisted = chat
                .project()
                .is_some_and(|shown| !rows.iter().any(|row| row.thread.as_str() == shown.as_str()));
            chat.projects = Projects {
                offered: Some(true),
                writable: reply.writable,
                rows: Some(rows),
            };
            // A project that is no longer listed cannot stay on display.
            if unlisted {
                chat.leave_project();
            }
            return Ok(());
        }
        Outcome::Refused { reason } if reason == Refusal::TooMany => Stop::TooMany,
        Outcome::Refused { .. } => Stop::Unavailable,
        _ => return Err(Stop::Unavailable),
    };
    chat.projects.offered = Some(true);
    chat.projects.writable = reply.writable;
    Err(stop)
}

/// The page goes on with the former conversation, as with an older host.
fn withdraw(chat: &mut Chat) -> Value {
    chat.projects = Projects {
        offered: Some(false),
        ..Projects::default()
    };
    chat.leave_project();
    json!({"status":"unsupported", "current":chat.thread().map(ThreadId::as_str)})
}

async fn show(session: &mut Session, home: &Path, grant: NonZeroU64) -> Result<Value> {
    let inside = session.chat.project().is_some();
    let outcome = match list(session, home, grant).await {
        Ok(()) => {
            let gone = inside && session.chat.project().is_none();
            return Ok(view(&session.chat, gone.then_some("gone")));
        }
        Err(Stop::Missing) => return Ok(withdraw(&mut session.chat)),
        Err(Stop::Unavailable) => "unavailable",
        Err(Stop::TooMany) => "too_many",
    };
    // A withdrawn grant ends the view here. Anything else must not.
    session.refresh_permissions().await?;
    Ok(view(&session.chat, Some(outcome)))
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

async fn open(session: &mut Session, home: &Path, grant: NonZeroU64, id: &str) -> Result<Value> {
    let row = listed(&session.chat.projects, id)?;
    let shown = entry(row)?;
    if session.chat.thread() == Some(&shown) {
        return Ok(view(&session.chat, None));
    }
    let call = Call::Open {
        project_id: row.project_id.clone(),
    };
    if read_kept(&mut session.chat, id)? {
        return Ok(view(&session.chat, Some("opened")));
    }
    let reply = exchange(session, home, grant, call).await;
    match opened(&mut session.chat, reply) {
        Answer::Done => Ok(view(&session.chat, Some("opened"))),
        Answer::Missing => Ok(withdraw(&mut session.chat)),
        Answer::Told(outcome) => relist(session, home, grant, outcome).await,
    }
}

/// Shows the kept messages of a deleted memory. The host opens no such project
/// but still serves its history, so nothing is asked here. `false` means that
/// the project needs the answer of the host.
fn read_kept(chat: &mut Chat, id: &str) -> Result<bool> {
    let row = listed(&chat.projects, id)?;
    if row.state != ProjectMemoryState::Deleted {
        return Ok(false);
    }
    let thread = entry(row)?;
    chat.enter(Some(thread));
    Ok(true)
}

async fn start_empty(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    id: &str,
) -> Result<Value> {
    let call = start(&session.chat.projects, id)?;
    let project_id = listed(&session.chat.projects, id)?.project_id.clone();
    let reply = exchange(session, home, grant, call).await;
    match started(&mut session.chat, reply) {
        Answer::Done => {}
        Answer::Missing => return Ok(withdraw(&mut session.chat)),
        Answer::Told(outcome) => return relist(session, home, grant, outcome).await,
    }
    // The empty memory is stored. Opening it is a request of its own and may
    // be repeated by the owner.
    let reply = exchange(session, home, grant, Call::Open { project_id }).await;
    match opened(&mut session.chat, reply) {
        Answer::Done => Ok(view(&session.chat, Some("started"))),
        _ => relist(session, home, grant, "started_closed").await,
    }
}

/// Only a deleted memory is started again, with the revision of the last list.
fn start(projects: &Projects, id: &str) -> Result<Call> {
    let row = listed(projects, id)?;
    if row.state != ProjectMemoryState::Deleted {
        return Err(Failure::Invalid);
    }
    Ok(Call::StartEmpty {
        project_id: row.project_id.clone(),
        expected_revision: row.revision,
    })
}

fn opened(chat: &mut Chat, reply: std::result::Result<Reply, SdkError>) -> Answer {
    match reply {
        Ok(Reply {
            result: Outcome::Opened { row },
            writable,
            ..
        }) => {
            let Ok(thread) = entry(&row) else {
                return Answer::Told("not_opened");
            };
            place(&mut chat.projects, row, writable);
            chat.enter(Some(thread));
            Answer::Done
        }
        Ok(reply) => Answer::Told(refused(&reply.result).unwrap_or("not_opened")),
        Err(error) if missing(&error) => Answer::Missing,
        Err(_) => Answer::Told("not_opened"),
    }
}

fn started(chat: &mut Chat, reply: std::result::Result<Reply, SdkError>) -> Answer {
    match reply {
        Ok(Reply {
            result: Outcome::Started { row },
            writable,
            ..
        }) => {
            place(&mut chat.projects, row, writable);
            Answer::Done
        }
        Ok(Reply {
            result: Outcome::Conflict { .. },
            ..
        }) => Answer::Told("changed"),
        Ok(reply) => Answer::Told(refused(&reply.result).unwrap_or("uncertain")),
        Err(error) if missing(&error) => Answer::Missing,
        // Refused on this device before anything was sent.
        Err(SdkError::InvalidInput { .. }) => Answer::Told("not_opened"),
        Err(_) => Answer::Told("uncertain"),
    }
}

/// The answer that changed nothing, if it is one.
fn refused(result: &Outcome) -> Option<&'static str> {
    match result {
        Outcome::Refused { reason } => Some(refusal(*reason)),
        Outcome::Protected {} => Some("protected"),
        _ => None,
    }
}

fn refusal(reason: Refusal) -> &'static str {
    match reason {
        Refusal::Unknown => "gone",
        Refusal::Locked => "locked",
        Refusal::Deleting => "deleting",
        Refusal::Deleted => "deleted",
        Refusal::Unavailable => "unusable",
        Refusal::TooMany => "too_many",
    }
}

fn listed<'a>(projects: &'a Projects, id: &str) -> Result<&'a Row> {
    let mut rows = projects.rows.iter().flatten();
    rows.find(|row| row.project_id.as_str() == id)
        .ok_or(Failure::Invalid)
}

/// The conversation ID of a list entry for the transcript.
fn entry(row: &Row) -> Result<ThreadId> {
    ThreadId::try_from_str(row.thread.as_str()).map_err(|_| Failure::Invalid)
}

fn place(projects: &mut Projects, row: Row, writable: bool) {
    projects.writable = writable;
    let mut rows = projects.rows.iter_mut().flatten();
    if let Some(known) = rows.find(|known| known.project_id == row.project_id) {
        *known = row;
    }
}

/// Projects with an open receipt that the last list does not have. Without a
/// list this is unknown.
fn orphans(chat: &Chat) -> Vec<ThreadId> {
    let Some(rows) = &chat.projects.rows else {
        return Vec::new();
    };
    let mut waiting = chat.waiting_projects();
    waiting.retain(|thread| {
        !rows
            .iter()
            .any(|row| row.thread.as_str() == thread.as_str())
    });
    waiting
}

fn acknowledge(chat: &mut Chat, project: Option<&str>) -> Result<()> {
    if let Some(id) = project {
        let thread = entry(listed(&chat.projects, id)?)?;
        return chat.give_up(&thread);
    }
    let orphans = orphans(chat);
    if orphans.is_empty() {
        return Err(Failure::Invalid);
    }
    orphans.iter().try_for_each(|thread| chat.give_up(thread))
}

/// The revision and the part of a project stay here.
fn view(chat: &Chat, outcome: Option<&str>) -> Value {
    let current = chat.thread().map(ThreadId::as_str);
    if chat.projects.offered.is_none() {
        return json!({"status":"unavailable", "current":current});
    }
    let rows: Option<Vec<_>> = chat.projects.rows.as_ref().map(|rows| {
        rows.iter()
            .map(|row| {
                let settings = row.settings.map(|settings| {
                    json!({"read_general":settings.read_general,
                        "read_projects":settings.read_projects})
                });
                json!({
                    "project":row.project_id.as_str(), "thread":row.thread.as_str(),
                    "label":row.label, "state":row.state, "settings":settings,
                    "pending":entry(row).is_ok_and(|thread| chat.waits(Some(&thread))),
                })
            })
            .collect()
    });
    json!({
        "status":"view", "writable":chat.projects.writable, "current":current,
        // Null means unknown.
        "rows":rows, "orphaned":!orphans(chat).is_empty(), "outcome":outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn id(n: usize) -> String {
        format!("{n:032x}")
    }

    fn thread(n: usize) -> std::result::Result<ThreadId, Box<dyn std::error::Error>> {
        Ok(ThreadId::try_from_str(format!("project-{n:064x}"))?)
    }

    fn row(n: usize, state: &str) -> Value {
        let mut row = json!({
            "project_id":id(n), "part_id":format!("{n:064x}"),
            "thread":format!("project-{n:064x}"), "label":"Notes", "revision":n + 6,
            "state":state,
        });
        if state == "isolated" {
            row["settings"] = json!({"read_general":true, "include_unknown_origin":true,
                "read_projects":false, "released":true});
        }
        row
    }

    fn reply(writable: bool, result: Value) -> serde_json::Result<Reply> {
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub", "issuer_key_fingerprint":vec![1u8; 32],
                              "tenant":"tenant", "user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host", "key_fingerprint":vec![2u8; 32], "epoch":1}
            },
            "definition":{"id":"personal", "revision":1, "digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2,
            "checked_at":"2026-01-02T10:00:00Z", "expires_at":"2026-01-02T10:01:30Z",
            "writable":writable, "result":result,
        }))
    }

    fn read(chat: &mut Chat, rows: &[Value]) -> TestResult {
        let answer = adopt(chat, reply(true, json!({"kind":"view", "rows":rows}))?);
        assert!(answer.is_ok());
        Ok(())
    }

    fn told(answer: &Answer) -> Option<&'static str> {
        match answer {
            Answer::Told(outcome) => Some(*outcome),
            Answer::Done | Answer::Missing => None,
        }
    }

    fn operation(value: Value) -> bool {
        serde_json::from_value::<Operation>(value).is_ok()
    }

    #[test]
    fn operations_are_strict() {
        for valid in [
            json!({"op":"list"}),
            json!({"op":"open", "project":id(1)}),
            json!({"op":"leave"}),
            json!({"op":"start_empty", "project":id(1)}),
            json!({"op":"acknowledge", "project":id(1)}),
            json!({"op":"acknowledge", "project":null}),
        ] {
            assert!(operation(valid));
        }
        for invalid in [
            json!({"op":"list", "project":id(1)}),
            json!({"op":"open"}),
            json!({"op":"open", "project":id(1), "thread":"house"}),
            json!({"op":"start_empty", "project":id(1), "revision":7}),
            json!({"op":"start_empty", "project":id(1), "expected_revision":7}),
            json!({"op":"create", "project":id(1)}),
            Value::Null,
        ] {
            assert!(!operation(invalid));
        }
    }

    #[test]
    fn only_a_listed_deleted_memory_is_started_with_the_known_revision() -> TestResult {
        let mut chat = Chat::default();
        // Nothing is known yet.
        assert!(listed(&chat.projects, &id(1)).is_err());
        read(&mut chat, &[row(1, "isolated"), row(2, "deleted")])?;
        assert!(listed(&chat.projects, &id(1)).is_ok());
        for wrong in [id(3), format!("{:064x}", 1), String::new()] {
            assert!(matches!(
                listed(&chat.projects, &wrong),
                Err(Failure::Invalid)
            ));
            assert!(matches!(
                start(&chat.projects, &wrong),
                Err(Failure::Invalid)
            ));
        }
        assert!(matches!(
            start(&chat.projects, &id(2)),
            Ok(Call::StartEmpty { project_id, expected_revision: 8 })
                if project_id.as_str() == id(2)
        ));
        for state in ["isolated", "locked", "deleting", "unavailable", "newer"] {
            read(&mut chat, &[row(1, state)])?;
            assert!(matches!(
                start(&chat.projects, &id(1)),
                Err(Failure::Invalid)
            ));
        }
        Ok(())
    }

    #[test]
    fn the_page_sees_every_state_but_no_revision_and_no_part() -> TestResult {
        let mut chat = Chat::default();
        let states = [
            "isolated",
            "locked",
            "deleting",
            "deleted",
            "unavailable",
            "unknown",
        ];
        let rows: Vec<_> = states
            .iter()
            .enumerate()
            .map(|(n, state)| row(n, state))
            .collect();
        read(&mut chat, &rows)?;
        let state = view(&chat, None);
        assert_eq!(state["writable"], json!(true));
        assert_eq!(state["current"], Value::Null);
        for (n, word) in states.iter().enumerate() {
            assert_eq!(state["rows"][n]["state"], json!(word));
            assert_eq!(state["rows"][n]["project"], json!(id(n)));
            assert_eq!(state["rows"][n]["pending"], json!(false));
        }
        assert_eq!(
            state["rows"][0]["settings"],
            json!({"read_general":true, "read_projects":false})
        );
        assert_eq!(state["rows"][1]["settings"], Value::Null);
        let text = state.to_string();
        assert!(!text.contains("revision") && !text.contains("part_id"));
        Ok(())
    }

    #[test]
    fn an_unknown_list_is_never_an_empty_one() -> TestResult {
        let mut chat = Chat::default();
        let unknown = json!({"status":"unavailable", "current":null});
        assert!(offered(&chat.projects));
        assert_eq!(view(&chat, Some("unavailable")), unknown);
        let refuse = |reason: &str| reply(true, json!({"kind":"refused", "reason":reason}));
        let first = adopt(&mut chat, refuse("unavailable")?);
        assert!(matches!(first, Err(Stop::Unavailable)));
        let state = view(&chat, None);
        assert_eq!(state["status"], json!("view"));
        assert_eq!(state["rows"], Value::Null);
        assert_eq!(state["orphaned"], json!(false));
        read(&mut chat, &[])?;
        assert_eq!(view(&chat, None)["rows"], json!([]));
        read(&mut chat, &[row(1, "isolated")])?;
        let second = adopt(&mut chat, refuse("too_many")?);
        assert!(matches!(second, Err(Stop::TooMany)));
        assert_eq!(view(&chat, None)["rows"][0]["project"], json!(id(1)));
        // Not an answer to a list at all.
        let other = adopt(&mut chat, reply(true, json!({"kind":"protected"}))?);
        assert!(matches!(other, Err(Stop::Unavailable)));
        Ok(())
    }

    #[test]
    fn an_opened_project_is_on_display_until_the_list_loses_it() -> TestResult {
        let mut chat = Chat::default();
        read(&mut chat, &[row(1, "locked"), row(2, "isolated")])?;
        let answer = json!({"kind":"opened", "row":row(1, "isolated")});
        let answer = opened(&mut chat, Ok(reply(true, answer)?));
        assert!(matches!(answer, Answer::Done));
        assert_eq!(chat.project(), Some(&thread(1)?));
        let state = view(&chat, Some("opened"));
        assert_eq!(state["current"], json!(thread(1)?.as_str()));
        assert_eq!(state["rows"][0]["state"], json!("isolated"));
        // A locked project stays on display. Its history decides.
        read(&mut chat, &[row(1, "locked"), row(2, "isolated")])?;
        assert!(chat.project().is_some());
        read(&mut chat, &[row(2, "isolated")])?;
        assert!(chat.thread().is_none());
        Ok(())
    }

    #[test]
    fn a_deleted_memory_on_display_takes_no_message() -> TestResult {
        let mut chat = Chat::default();
        read(&mut chat, &[row(1, "isolated"), row(2, "deleted")])?;
        assert!(!chat.read_only());
        chat.enter(Some(thread(1)?));
        assert!(!chat.read_only());
        read(&mut chat, &[row(1, "deleted"), row(2, "deleted")])?;
        assert_eq!(chat.project(), Some(&thread(1)?));
        assert!(chat.read_only());
        let answer = json!({"kind":"started", "row":row(1, "isolated")});
        assert!(matches!(
            started(&mut chat, Ok(reply(true, answer)?)),
            Answer::Done
        ));
        assert!(!chat.read_only());
        Ok(())
    }

    #[test]
    fn the_kept_chat_of_a_deleted_memory_opens_only_for_reading() -> TestResult {
        let mut chat = Chat::default();
        assert!(matches!(
            read_kept(&mut chat, &id(1)),
            Err(Failure::Invalid)
        ));
        chat.enter(Some(ThreadId::try_from_str("house")?));
        // Reading needs no right to change projects.
        let rows = json!({"kind":"view", "rows":[row(1, "deleted"), row(2, "isolated")]});
        assert!(adopt(&mut chat, reply(false, rows)?).is_ok());
        assert!(matches!(
            read_kept(&mut chat, &id(3)),
            Err(Failure::Invalid)
        ));
        assert!(matches!(read_kept(&mut chat, &id(1)), Ok(true)));
        assert_eq!(chat.project(), Some(&thread(1)?));
        assert!(chat.read_only());
        let state = view(&chat, Some("opened"));
        assert_eq!(state["current"], json!(thread(1)?.as_str()));
        assert_eq!(state["rows"][0]["state"], json!("deleted"));
        chat.leave_project();
        assert_eq!(chat.thread().map(ThreadId::as_str), Some("house"));
        // Every other state needs the answer of the host.
        for state in ["isolated", "locked", "deleting", "unavailable", "newer"] {
            read(&mut chat, &[row(1, state)])?;
            assert!(matches!(read_kept(&mut chat, &id(1)), Ok(false)));
            assert!(chat.project().is_none());
        }
        Ok(())
    }

    #[test]
    fn a_started_memory_is_not_yet_open() -> TestResult {
        let mut chat = Chat::default();
        read(&mut chat, &[row(1, "deleted")])?;
        let answer = json!({"kind":"started", "row":row(1, "isolated")});
        let answer = started(&mut chat, Ok(reply(true, answer)?));
        assert!(matches!(answer, Answer::Done));
        assert!(chat.project().is_none());
        assert_eq!(view(&chat, None)["rows"][0]["state"], json!("isolated"));
        Ok(())
    }

    #[test]
    fn every_refusal_has_its_word_and_an_unknown_end_stays_uncertain() -> TestResult {
        let mut chat = Chat::default();
        for (reason, word) in [
            ("unknown", "gone"),
            ("locked", "locked"),
            ("deleting", "deleting"),
            ("deleted", "deleted"),
            ("unavailable", "unusable"),
            ("too_many", "too_many"),
        ] {
            let answer = || reply(true, json!({"kind":"refused", "reason":reason}));
            assert_eq!(told(&opened(&mut chat, Ok(answer()?))), Some(word));
            assert_eq!(told(&started(&mut chat, Ok(answer()?))), Some(word));
        }
        for (result, on_open, on_start) in [
            (json!({"kind":"protected"}), "protected", "protected"),
            (
                json!({"kind":"conflict", "revision":9}),
                "not_opened",
                "changed",
            ),
            (json!({"kind":"view", "rows":[]}), "not_opened", "uncertain"),
        ] {
            let first = opened(&mut chat, Ok(reply(false, result.clone())?));
            assert_eq!(told(&first), Some(on_open));
            let second = started(&mut chat, Ok(reply(false, result)?));
            assert_eq!(told(&second), Some(on_start));
        }
        let lost = || SdkError::RemoteCall(harwness_sdk::RemoteCallErrorKind::Transport);
        assert_eq!(told(&opened(&mut chat, Err(lost()))), Some("not_opened"));
        assert_eq!(told(&started(&mut chat, Err(lost()))), Some("uncertain"));
        let local = SdkError::InvalidInput {
            field: "assistant",
            reason: "expired".into(),
        };
        assert_eq!(told(&started(&mut chat, Err(local))), Some("not_opened"));
        assert!(chat.thread().is_none());
        Ok(())
    }

    #[test]
    fn an_open_receipt_can_be_removed_from_every_closed_project() -> TestResult {
        let mut chat = Chat::default();
        read(&mut chat, &[row(1, "isolated"), row(2, "isolated")])?;
        for n in [1, 2] {
            chat.enter(Some(thread(n)?));
            chat.open_receipt();
        }
        chat.leave_project();
        assert!(matches!(
            acknowledge(&mut chat, None),
            Err(Failure::Invalid)
        ));
        read(&mut chat, &[row(1, "locked")])?;
        let state = view(&chat, None);
        assert_eq!(state["rows"][0]["pending"], json!(true));
        assert_eq!(state["orphaned"], json!(true));
        assert!(acknowledge(&mut chat, Some(&id(2))).is_err());
        assert!(acknowledge(&mut chat, None).is_ok());
        assert_eq!(view(&chat, None)["orphaned"], json!(false));
        // The listed project keeps its own receipt until it is named.
        assert!(chat.pending());
        assert!(acknowledge(&mut chat, Some(&id(1))).is_ok());
        assert!(!chat.pending());
        Ok(())
    }

    #[test]
    fn a_missing_function_hides_itself_and_shows_the_former_conversation() -> TestResult {
        let mut chat = Chat::default();
        read(&mut chat, &[row(1, "isolated")])?;
        chat.enter(Some(ThreadId::try_from_str("house")?));
        chat.enter(Some(thread(1)?));
        assert_eq!(
            withdraw(&mut chat),
            json!({"status":"unsupported", "current":"house"})
        );
        assert!(!offered(&chat.projects) && chat.projects.rows.is_none());
        Ok(())
    }
}
