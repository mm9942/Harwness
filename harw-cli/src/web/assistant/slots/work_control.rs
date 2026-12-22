//! Starting, stopping, pausing, resuming and instructing a job. The browser
//! only sees random handles. Job selectors, digests, request IDs and the
//! host's review token stay in this bridge. A change is previewed first and
//! sent once. Afterwards only its receipt is read.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::uia::AssistantInstanceKey;
use harw_tui::hosted::HostedConnector as _;
use harw_types::{ContentDigest, ItemId};
use harwness_sdk::{
    ASSISTANT_WORK_INSTRUCTION_BYTES, ASSISTANT_WORK_PAGE, AssistantHistoryRole,
    AssistantWorkChange as Change, AssistantWorkControlAction as Call,
    AssistantWorkControlReply as Reply, AssistantWorkControlResult as Outcome,
    AssistantWorkControlTarget as Target, AssistantWorkFilter as Filter, AssistantWorkKind as Kind,
    AssistantWorkListAction, AssistantWorkListResult, AssistantWorkOperation as Step,
    AssistantWorkOutcome as Done, AssistantWorkReceipt as Receipt, AssistantWorkRights as Rights,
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

const LEASE: Duration = Duration::from_secs(90);

/// Belongs to one selection. Only a sent request outlives it.
#[derive(Default)]
pub(in super::super) struct State {
    /// Rights from the last answer. None means not asked.
    rights: Option<Rights>,
    rows: Option<Rows>,
    opened: Option<Opened>,
    proposal: Option<Proposal>,
    sent: Option<Sent>,
}

impl State {
    pub(in super::super) fn retire(&mut self) {
        let sent = self.sent.take();
        *self = Self {
            sent,
            ..Self::default()
        };
    }
}

struct Rows {
    grant: NonZeroU64,
    items: Vec<(String, String)>,
}

/// What the next preview can refer to.
struct Opened {
    grant: NonZeroU64,
    subject: Subject,
}

enum Subject {
    Job(Box<Target>),
    /// An own message that this browser has displayed in full.
    Message {
        source: ItemId,
        digest: ContentDigest,
        workspaces: Vec<String>,
    },
}

/// One host preview. It is sent at most once.
struct Proposal {
    handle: String,
    request_id: String,
    change: Change,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
}

/// The last sent change without a final answer.
struct Sent {
    instance: AssistantInstanceKey,
    request_id: String,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Rights {},
    List {},
    Open {
        item: String,
    },
    /// `head` and `message` name what the browser shows. The bridge reads the
    /// text again itself.
    Start {
        head: String,
        message: String,
    },
    Preview {
        operation: Step,
        text: Option<String>,
        workspace: Option<String>,
    },
    Apply {
        review: String,
    },
    Receipt {},
}

/// The host decides about each right. After it refused all of them, this
/// function is no longer offered.
fn available(session: &Session) -> bool {
    session.work_control.rights != Some(Rights::default())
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
    _access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(handle(session, home, operation))
}

async fn handle(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    // Any further step ends an earlier preview, even an unreadable one.
    let proposal = session.work_control.proposal.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    match operation {
        Operation::Rights {} => rights(session, home).await,
        Operation::List {} => list(session, home).await,
        Operation::Open { item } => open(session, home, &item).await,
        Operation::Start { head, message } => start(session, home, &head, &message).await,
        Operation::Preview {
            operation,
            text,
            workspace,
        } => preview(session, home, operation, text, workspace).await,
        Operation::Apply { review } => {
            let proposal = proposal
                .filter(|proposal| proposal.handle == review)
                .ok_or(Failure::Review)?;
            apply(session, home, proposal).await
        }
        Operation::Receipt {} => receipt(session, home).await,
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

/// One exchange. After a sent confirmation every failure is uncertain.
async fn exchange(
    session: &mut Session,
    home: &Path,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let start = Instant::now();
    let lease = lease(session, start)?;
    let until = limit.map_or(lease, |limit| limit.min(lease));
    let writing = action.writes();
    if !current(session, home, until) {
        return Err(Failure::Expired);
    }
    let result = session
        .client
        .work_control_if_current(&session.selection, grant, action, || {
            current(session, home, until)
        })
        .await;
    let reply = match result {
        Ok(reply) => reply,
        Err(_) if writing => return Ok(Answer::Status(status("uncertain"))),
        Err(error) => {
            return match Failure::from(error) {
                Failure::Busy => Ok(Answer::Status(status("busy"))),
                // A withdrawn grant still ends the login here.
                Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                    session.refresh_permissions().await?;
                    Ok(Answer::Status(status("unavailable")))
                }
                failure => Err(failure),
            };
        }
    };
    if reply.grant_revision != grant {
        return Ok(Answer::Status(status(if writing {
            "uncertain"
        } else {
            "changed"
        })));
    }
    session.work_control.rights = Some(reply.rights);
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

/// Whether a sent change of the selected assistant still has no final answer.
fn unsettled(session: &Session) -> bool {
    session.work_control.sent.as_ref().is_some_and(|sent| {
        session
            .selection
            .presentation()
            .is_some_and(|view| view.instance.key == sent.instance)
    })
}

/// A random name for one job of the current grant.
fn name(session: &mut Session, grant: NonZeroU64, work: String) -> Result<String> {
    let handle = token()?;
    let entry = (handle.clone(), work);
    match &mut session.work_control.rows {
        Some(rows) if rows.grant == grant => rows.items.push(entry),
        rows => {
            *rows = Some(Rows {
                grant,
                items: vec![entry],
            });
        }
    }
    Ok(handle)
}

async fn rights(session: &mut Session, home: &Path) -> Result<Value> {
    match exchange(session, home, Call::Inspect { work: None }, None).await? {
        Answer::Reply(reply, _) => Ok(json!({
            "status":"rights", "rights":show_rights(reply.rights),
            "unsettled":unsettled(session),
        })),
        Answer::Status(status) => Ok(status),
    }
}

/// Running and waiting jobs. `listed` says whether they could be read at all.
async fn list(session: &mut Session, home: &Path) -> Result<Value> {
    session.work_control.rows = None;
    session.work_control.opened = None;
    let action = Call::Inspect { work: None };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let mut shown = Vec::new();
    let (mut listed, mut partial) = (true, false);
    if reply.rights.cancel || reply.rights.steer {
        for state in [Filter::Running, Filter::Waiting] {
            let Some(page) = jobs(session, home, reply.grant_revision, state, until).await? else {
                listed = false;
                break;
            };
            let AssistantWorkListResult::Page { rows, next, gaps } = page else {
                return Err(Failure::Changed);
            };
            partial |= next.is_some() || !gaps.is_empty();
            for row in rows {
                if !matches!(row.kind, Kind::Job | Kind::Cycle) {
                    continue;
                }
                let item = name(session, reply.grant_revision, row.work)?;
                shown.push(json!({
                    "item":item, "kind":row.kind, "title":row.title, "state":row.state,
                    "waiting":row.waiting, "updated_at":row.updated_at.to_string(),
                }));
            }
        }
    }
    if until <= Instant::now() {
        return Err(Failure::Page);
    }
    Ok(json!({
        "status":"jobs", "valid_ms":millis(until), "rights":show_rights(reply.rights),
        "unsettled":unsettled(session), "listed":listed, "partial":partial, "rows":shown,
    }))
}

/// None means that the list is not available to this device right now.
async fn jobs(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    state: Filter,
    until: Instant,
) -> Result<Option<AssistantWorkListResult>> {
    let observes = session.permissions.as_ref().is_some_and(|grant| {
        grant
            .capabilities
            .contains(&Capability::ObserveActivity)
    });
    if !observes {
        return Ok(None);
    }
    let action = AssistantWorkListAction::Page {
        state: Some(state),
        after: None,
        limit: ASSISTANT_WORK_PAGE,
    };
    let reply = session
        .client
        .work_list_if_current(&session.selection, grant, action, || {
            current(session, home, until)
        })
        .await;
    match reply {
        Ok(reply) if reply.grant_revision == grant => Ok(Some(reply.result)),
        Ok(_) => Err(Failure::Page),
        Err(error) => match Failure::from(error) {
            Failure::Denied | Failure::Unsupported | Failure::Offline | Failure::Busy => Ok(None),
            failure => Err(failure),
        },
    }
}

async fn open(session: &mut Session, home: &Path, item: &str) -> Result<Value> {
    session.work_control.opened = None;
    let grant = grant_revision(session)?;
    let Some(rows) = session
        .work_control
        .rows
        .as_ref()
        .filter(|rows| rows.grant == grant)
    else {
        return Ok(status("changed"));
    };
    let work = rows
        .items
        .iter()
        .find(|(token, _)| token == item)
        .map(|(_, work)| work.clone())
        .ok_or(Failure::Invalid)?;
    let action = Call::Inspect { work: Some(work) };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    match reply.result {
        Outcome::View {
            target: Some(target),
            ..
        } => {
            let data = json!({
                "status":"job", "valid_ms":millis(until), "rights":show_rights(reply.rights),
                "job":show_job(&target, reply.rights),
            });
            session.work_control.opened = Some(Opened {
                grant,
                subject: Subject::Job(target),
            });
            Ok(data)
        }
        Outcome::Protected => Ok(status("protected")),
        _ => Err(Failure::Changed),
    }
}

/// Prepares new work from one displayed own message. Nothing starts here.
async fn start(session: &mut Session, home: &Path, head: &str, message: &str) -> Result<Value> {
    session.work_control.opened = None;
    let grant = grant_revision(session)?;
    let begun = Instant::now();
    let limit = lease(session, begun)?;
    if !current(session, home, limit) {
        return Err(Failure::Expired);
    }
    let page = session
        .chat
        .displayed_page(&session.client, &session.selection, head, message, || {
            current(session, home, limit)
        })
        .await?;
    let own = page
        .messages
        .iter()
        .find(|row| row.id.as_str() == message)
        .filter(|row| row.role == AssistantHistoryRole::User)
        .ok_or(Failure::Invalid)?;
    // The first part of a long message never counts as its whole text.
    if own.truncated {
        return Ok(status("too_long"));
    }
    let source = own.id.clone();
    let digest = ContentDigest::of(own.text.as_bytes());
    // A longer message leaves the task empty. It is never cut.
    let task = (own.text.len() <= ASSISTANT_WORK_INSTRUCTION_BYTES).then(|| own.text.clone());
    let action = Call::Inspect { work: None };
    let (reply, started) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, started) => (*reply, started),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, started)?;
    let Outcome::View { workspaces, .. } = reply.result else {
        return Err(Failure::Changed);
    };
    if !reply.rights.admit {
        return Ok(status("protected"));
    }
    let data = json!({
        "status":"start", "valid_ms":millis(until), "rights":show_rights(reply.rights),
        "message":message, "task":task, "workspaces":workspaces,
    });
    session.work_control.opened = Some(Opened {
        grant,
        subject: Subject::Message {
            source,
            digest,
            workspaces,
        },
    });
    Ok(data)
}

/// The exact change for what is open. A text belongs only to new work and to
/// an instruction.
fn change(
    subject: &Subject,
    operation: Step,
    text: Option<String>,
    workspace: Option<String>,
) -> Result<Change> {
    let change = match (subject, operation, text, workspace) {
        (
            Subject::Message {
                source,
                digest,
                workspaces,
            },
            Step::Admit,
            Some(objective),
            Some(workspace),
        ) if workspaces.contains(&workspace) => Change::Admit {
            source: source.clone(),
            source_digest: *digest,
            thread: None,
            objective,
            workspace: Some(workspace),
        },
        (Subject::Job(job), Step::Steer, Some(text), None) if job.can_steer => Change::Steer {
            work: job.work.clone(),
            expected: job.revision,
            lease_epoch: job.lease_epoch,
            text,
        },
        (Subject::Job(job), Step::Cancel, None, None) if job.can_cancel => Change::Cancel {
            work: job.work.clone(),
            expected: job.revision,
            lease_epoch: job.lease_epoch,
        },
        (Subject::Job(job), Step::Pause, None, None) if job.can_pause => Change::Pause {
            work: job.work.clone(),
            expected: job.revision,
            lease_epoch: job.lease_epoch,
        },
        (Subject::Job(job), Step::Resume, None, None) if job.can_resume => Change::Resume {
            work: job.work.clone(),
            expected: job.revision,
            lease_epoch: job.lease_epoch,
        },
        _ => return Err(Failure::Invalid),
    };
    change.validate().map_err(|_| Failure::Invalid)?;
    Ok(change)
}

async fn preview(
    session: &mut Session,
    home: &Path,
    operation: Step,
    text: Option<String>,
    workspace: Option<String>,
) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(opened) = session
        .work_control
        .opened
        .as_ref()
        .filter(|opened| opened.grant == grant)
    else {
        return Ok(status("changed"));
    };
    let shown = text.clone();
    let change = change(&opened.subject, operation, text, workspace)?;
    let action = Call::Preview {
        change: change.clone(),
    };
    let (reply, start) = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let Outcome::Review {
        review,
        review_until,
        target,
        workspace,
    } = &reply.result
    else {
        // What was opened is no longer current.
        session.work_control.opened = None;
        return refused(&reply.result);
    };
    let until = deadline(session, &reply, *review_until, start)?;
    let handle = token()?;
    let data = json!({
        "status":"review", "valid_ms":millis(until), "rights":show_rights(reply.rights),
        "review":handle, "operation":operation, "text":shown, "workspace":workspace,
        "job":target.as_ref().map(|target| show_job(target, reply.rights)),
    });
    session.work_control.proposal = Some(Proposal {
        handle,
        request_id: token()?,
        change,
        review: review.clone(),
        review_until: *review_until,
        until,
        grant,
    });
    Ok(data)
}

/// The answer without a receipt. Nothing was changed.
fn refused(result: &Outcome) -> Result<Value> {
    match result {
        Outcome::Conflict => Ok(status("conflict")),
        Outcome::Protected => Ok(status("protected")),
        _ => Err(Failure::Changed),
    }
}

async fn apply(session: &mut Session, home: &Path, proposal: Proposal) -> Result<Value> {
    if proposal.grant != grant_revision(session)? || proposal.until <= Instant::now() {
        return Ok(status("changed"));
    }
    let instance = session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .instance
        .key
        .clone();
    // Whatever happens next, a further change needs a current view.
    session.work_control.opened = None;
    let earlier = session.work_control.sent.replace(Sent {
        instance,
        request_id: proposal.request_id.clone(),
    });
    let action = Call::Apply {
        request_id: proposal.request_id,
        change: proposal.change,
        review: proposal.review,
        review_until: proposal.review_until,
    };
    let reply = match exchange(session, home, action, Some(proposal.until)).await {
        Ok(Answer::Reply(reply, _)) => *reply,
        Ok(Answer::Status(status)) => return Ok(status),
        Err(failure) => {
            // Only a check before the request ends here, so nothing was sent.
            session.work_control.sent = earlier;
            return Err(failure);
        }
    };
    match &reply.result {
        Outcome::Receipt { receipt } => settled(session, &reply, receipt),
        result => match refused(result) {
            Ok(value) => {
                session.work_control.sent = None;
                Ok(value)
            }
            // An unexpected answer to a sent change proves nothing.
            Err(_) => Ok(status("uncertain")),
        },
    }
}

/// Reads what became of the last sent change. It is never sent again.
async fn receipt(session: &mut Session, home: &Path) -> Result<Value> {
    if !unsettled(session) {
        return Ok(status("settled"));
    }
    let Some(sent) = &session.work_control.sent else {
        return Ok(status("settled"));
    };
    let action = Call::Receipt {
        request_id: sent.request_id.clone(),
    };
    let reply = match exchange(session, home, action, None).await? {
        Answer::Reply(reply, _) => *reply,
        Answer::Status(status) => return Ok(status),
    };
    match &reply.result {
        Outcome::Receipt { receipt } => settled(session, &reply, receipt),
        // The host writes a receipt before it acts, so nothing was done.
        Outcome::NoReceipt => {
            session.work_control.sent = None;
            Ok(json!({"status":"no_receipt", "rights":show_rights(reply.rights)}))
        }
        _ => Err(Failure::Changed),
    }
}

/// Everything except a mere request is a final answer.
fn settled(session: &mut Session, reply: &Reply, receipt: &Receipt) -> Result<Value> {
    if receipt.outcome != Done::Requested {
        session.work_control.sent = None;
    }
    let item = name(session, reply.grant_revision, receipt.work.clone())?;
    Ok(show_receipt(&item, reply.rights, receipt))
}

fn show_rights(rights: Rights) -> Value {
    json!({"admit":rights.admit, "cancel":rights.cancel, "steer":rights.steer})
}

/// Numbers are text, because JavaScript would round them.
fn show_receipt(item: &str, rights: Rights, receipt: &Receipt) -> Value {
    json!({
        "status":"receipt", "rights":show_rights(rights), "item":item,
        "operation":receipt.operation, "outcome":receipt.outcome,
        "revision":receipt.revision.map(|revision| revision.to_string()),
        "recorded_at":receipt.recorded_at.to_string(),
    })
}

/// Only what is possible and permitted is offered.
fn show_job(job: &Target, rights: Rights) -> Value {
    json!({
        "kind":job.kind, "title":job.title, "state":job.state,
        "revision":job.revision.to_string(),
        "can_cancel":job.can_cancel && rights.cancel,
        "can_steer":job.can_steer && rights.steer,
        "can_pause":job.can_pause && rights.steer,
        "can_resume":job.can_resume && rights.steer,
    })
}

#[cfg(test)]
mod tests {
    use harwness_sdk::AssistantWorkState as WorkState;

    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const ALL: Rights = Rights {
        admit: true,
        cancel: true,
        steer: true,
    };

    fn job() -> Target {
        Target {
            work: "private-work".into(),
            kind: Kind::Job,
            title: Some("Compare offers".into()),
            state: WorkState::Running,
            revision: u64::MAX - 1,
            lease_epoch: 2,
            can_cancel: true,
            can_steer: false,
            can_pause: true,
            can_resume: false,
        }
    }

    fn message() -> Subject {
        Subject::Message {
            source: ItemId("private-item".into()),
            digest: ContentDigest::of(b"Compare the offers"),
            workspaces: vec!["notes".into()],
        }
    }

    #[test]
    fn an_operation_never_carries_a_job_digest_or_host_token() {
        let read = |value| serde_json::from_value::<Operation>(value).is_ok();
        for accepted in [
            json!({"op":"rights"}),
            json!({"op":"list"}),
            json!({"op":"open","item":"handle"}),
            json!({"op":"start","head":"head","message":"m"}),
            json!({"op":"preview","operation":"cancel","text":null,"workspace":null}),
            json!({"op":"preview","operation":"admit","text":"Compare","workspace":"notes"}),
            json!({"op":"apply","review":"handle"}),
            json!({"op":"receipt"}),
        ] {
            assert!(read(accepted.clone()), "{accepted}");
            assert!(!(SLOT.needs_device)(&accepted));
        }
        for refused in [
            json!({"op":"open","item":"handle","work":"job"}),
            json!({"op":"start","head":"head","message":"m","text":"other"}),
            json!({"op":"preview","operation":"delete","text":null,"workspace":null}),
            json!({"op":"preview","operation":"cancel","text":null,"workspace":null,"expected":1}),
            json!({"op":"apply","review":"handle","request_id":"r"}),
            json!({"op":"receipt","request_id":"r"}),
        ] {
            assert!(!read(refused.clone()), "{refused}");
        }
    }

    #[test]
    fn only_a_possible_change_of_the_opened_job_is_built() {
        let subject = Subject::Job(Box::new(job()));
        let build = |operation, text: Option<&str>| {
            change(&subject, operation, text.map(str::to_owned), None)
        };
        assert!(matches!(
            build(Step::Cancel, None),
            Ok(Change::Cancel { work, expected, lease_epoch: 2 })
                if work == "private-work" && expected == u64::MAX - 1
        ));
        assert!(matches!(
            build(Step::Pause, None),
            Ok(Change::Pause { .. })
        ));
        for (operation, text) in [
            (Step::Resume, None),
            (Step::Steer, Some("Be brief")),
            (Step::Cancel, Some("Be brief")),
            (Step::Admit, Some("Be brief")),
        ] {
            assert!(build(operation, text).is_err());
        }
    }

    #[test]
    fn new_work_needs_a_message_and_an_offered_workspace() {
        let build = |text: Option<&str>, workspace: Option<&str>| {
            change(
                &message(),
                Step::Admit,
                text.map(str::to_owned),
                workspace.map(str::to_owned),
            )
        };
        assert!(matches!(
            build(Some("Compare two offers"), Some("notes")),
            Ok(Change::Admit { source, source_digest, thread: None, .. })
                if source.as_str() == "private-item"
                    && source_digest == ContentDigest::of(b"Compare the offers")
        ));
        for (text, workspace) in [
            (Some("Compare"), None),
            (Some("Compare"), Some("other")),
            (None, Some("notes")),
            (Some(" "), Some("notes")),
        ] {
            assert!(build(text, workspace).is_err());
        }
    }

    #[test]
    fn a_shown_job_hides_its_selector_and_refused_changes() {
        let shown = show_job(&job(), ALL);
        assert_eq!(shown["revision"], (u64::MAX - 1).to_string());
        assert_eq!(
            (&shown["can_cancel"], &shown["can_steer"]),
            (&json!(true), &json!(false))
        );
        assert!(!shown.to_string().contains("private"));
        let shown = show_job(&job(), Rights::default());
        for flag in ["can_cancel", "can_steer", "can_pause", "can_resume"] {
            assert_eq!(shown[flag], json!(false), "{flag}");
        }
    }

    #[test]
    fn a_receipt_keeps_an_unknown_outcome_and_revision_unknown() {
        let shown = show_receipt(
            "handle",
            ALL,
            &Receipt {
                request_id: "private-request".into(),
                operation: Step::Cancel,
                work: "private-work".into(),
                outcome: Done::Unconfirmed,
                revision: None,
                recorded_at: Timestamp::UNIX_EPOCH,
                replay: false,
            },
        );
        assert_eq!(shown["outcome"], json!("unconfirmed"));
        assert!(shown["revision"].is_null());
        assert!(!shown.to_string().contains("private"));
    }

    #[test]
    fn only_a_sent_request_outlives_the_selection() -> TestResult {
        let instance = serde_json::from_value(json!({
            "scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                "tenant": "t", "user_id": "owner"}, "instance_id": "one",
        }))?;
        let mut state = State {
            rights: Some(ALL),
            rows: Some(Rows {
                grant: NonZeroU64::MIN,
                items: Vec::new(),
            }),
            opened: Some(Opened {
                grant: NonZeroU64::MIN,
                subject: message(),
            }),
            proposal: None,
            sent: Some(Sent {
                instance,
                request_id: "request".into(),
            }),
        };
        state.retire();
        assert!(state.rights.is_none() && state.rows.is_none() && state.opened.is_none());
        assert!(state.sent.is_some());
        Ok(())
    }

    #[test]
    fn a_refusal_is_no_receipt() {
        assert!(refused(&Outcome::Conflict).is_ok_and(|value| value["status"] == "conflict"));
        assert!(refused(&Outcome::Protected).is_ok_and(|value| value["status"] == "protected"));
        assert!(refused(&Outcome::NoReceipt).is_err());
    }
}
