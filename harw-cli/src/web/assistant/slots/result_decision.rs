//! Decisions on finished results. The browser only sees random handles.
//! Targets, digests, the sharing revision and the host's review token stay in
//! this bridge. A decision is previewed first and sent once, and it grants
//! nothing, so it needs no code from the enrolled device.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantDecidableResult as Row, AssistantDecisionRecord as Record,
    AssistantResultContent as Content, AssistantResultDecision as Decision,
    AssistantResultDecisionAction as Call, AssistantResultDecisionChange as Change,
    AssistantResultDecisionReply as Reply, AssistantResultDecisionResult as Outcome,
    AssistantResultReference as Reference, AssistantResultTarget as Target,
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

/// Belongs to one selection and ends with it.
#[derive(Default)]
pub(in super::super) struct State {
    rows: Option<Rows>,
    opened: Option<Opened>,
    proposal: Option<Proposal>,
}

struct Rows {
    grant: NonZeroU64,
    share: NonZeroU64,
    items: Vec<(String, Target)>,
}

/// The one result that a decision can refer to.
struct Opened {
    grant: NonZeroU64,
    share: NonZeroU64,
    writable: bool,
    target: Target,
    result: Reference,
    /// Revision of the newest decision, zero if there is none.
    expected: u64,
}

/// One host preview. It is sent at most once.
struct Proposal {
    handle: String,
    change: Change,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
    share: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List {},
    Open {
        item: String,
    },
    Preview {
        decision: Decision,
        note: Option<String>,
    },
    Apply {
        review: String,
    },
}

/// The host decides about the right to observe and to decide, so this is only
/// a candidate.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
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
    let proposal = session.result_decision.proposal.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    if session.chat.pending() {
        return Err(Failure::Unknown);
    }
    match operation {
        Operation::List {} => list(session, home).await,
        Operation::Open { item } => open(session, home, &item).await,
        Operation::Preview { decision, note } => preview(session, home, decision, note).await,
        Operation::Apply { review } => {
            let proposal = proposal
                .filter(|proposal| proposal.handle == review)
                .ok_or(Failure::Review)?;
            apply(session, home, proposal).await
        }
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

/// One exchange. After a sent confirmation every failure is uncertain.
async fn exchange(
    session: &mut Session,
    home: &Path,
    share: Option<NonZeroU64>,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let start = Instant::now();
    let lease = session
        .expires
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let until = limit.map_or(lease, |limit| limit.min(lease));
    let writing = action.writes();
    let current = || {
        session.source.verify().is_ok()
            && session.binding.current(home)
            && session
                .grant_until
                .is_some_and(|until| until > Instant::now())
            && session.expires > Instant::now()
            && until > Instant::now()
    };
    if !current() {
        return Err(Failure::Expired);
    }
    let result = session
        .client
        .result_decision_if_current(&session.selection, grant, share, action, current)
        .await;
    let reply = match result {
        Ok(reply) => reply,
        Err(_) if writing => return Ok(Answer::Status(status("uncertain"))),
        Err(error) => {
            return match Failure::from(error) {
                // A withdrawn grant still ends the login here.
                Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                    session.refresh_permissions().await?;
                    Ok(Answer::Status(status("unavailable")))
                }
                failure => Err(failure),
            };
        }
    };
    if reply.grant_revision != grant || share.is_some_and(|share| share != reply.sharing_revision) {
        return Ok(Answer::Status(status(if writing {
            "uncertain"
        } else {
            "changed"
        })));
    }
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
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    if until <= Instant::now() {
        return Err(Failure::Page);
    }
    Ok(until)
}

fn millis(until: Instant) -> u128 {
    until.saturating_duration_since(Instant::now()).as_millis()
}

async fn list(session: &mut Session, home: &Path) -> Result<Value> {
    session.result_decision = State::default();
    let (reply, start) = match exchange(session, home, None, Call::List {}, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::List { rows, partial } = reply.result else {
        return Err(Failure::Changed);
    };
    let mut items = Vec::with_capacity(rows.len());
    let mut shown = Vec::with_capacity(rows.len());
    for row in rows {
        let item = token()?;
        shown.push(show_row(&item, &row));
        items.push((item, row.target));
    }
    session.result_decision.rows = Some(Rows {
        grant: reply.grant_revision,
        share: reply.sharing_revision,
        items,
    });
    Ok(json!({
        "status":"results", "valid_ms":millis(until), "partial":partial, "rows":shown,
    }))
}

async fn open(session: &mut Session, home: &Path, item: &str) -> Result<Value> {
    session.result_decision.opened = None;
    let grant = grant_revision(session)?;
    let Some(rows) = session
        .result_decision
        .rows
        .as_ref()
        .filter(|rows| rows.grant == grant)
    else {
        return Ok(status("changed"));
    };
    let target = rows
        .items
        .iter()
        .find(|(token, _)| token == item)
        .map(|(_, target)| target.clone())
        .ok_or(Failure::Invalid)?;
    let share = rows.share;
    let action = Call::Inspect { target };
    let (reply, start) = match exchange(session, home, Some(share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    match reply.result {
        Outcome::View {
            target,
            result,
            current,
            history,
            content,
            ..
        } => {
            let data = json!({
                "status":"result", "valid_ms":millis(until), "writable":reply.writable,
                "content":content.as_ref().map(show_content),
                "current":current.as_ref().map(show_record),
                "history":history.iter().map(show_record).collect::<Vec<_>>(),
            });
            session.result_decision.opened = Some(Opened {
                grant: reply.grant_revision,
                share: reply.sharing_revision,
                writable: reply.writable,
                target,
                result,
                expected: newest(current.as_ref(), &history),
            });
            Ok(data)
        }
        Outcome::Unavailable { .. } => Ok(status("missing")),
        _ => Err(Failure::Changed),
    }
}

/// The history also holds decisions on earlier results, whose revisions go on.
fn newest(current: Option<&Record>, history: &[Record]) -> u64 {
    current
        .into_iter()
        .chain(history)
        .map(|record| record.revision.get())
        .max()
        .unwrap_or(0)
}

async fn preview(
    session: &mut Session,
    home: &Path,
    decision: Decision,
    note: Option<String>,
) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(opened) = session
        .result_decision
        .opened
        .as_ref()
        .filter(|opened| opened.grant == grant)
    else {
        return Ok(status("changed"));
    };
    if !opened.writable {
        return Err(Failure::Invalid);
    }
    let change = Change {
        target: opened.target.clone(),
        result: opened.result.clone(),
        expected: opened.expected,
        decision,
        note,
    };
    change.validate().map_err(|_| Failure::Invalid)?;
    let share = opened.share;
    let action = Call::Preview {
        change: change.clone(),
    };
    let (reply, start) = match exchange(session, home, Some(share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let Outcome::Review {
        review,
        review_until,
    } = &reply.result
    else {
        // The opened result is no longer the current one.
        session.result_decision.opened = None;
        return refused(&reply.result);
    };
    let until = deadline(session, &reply, *review_until, start)?;
    let handle = token()?;
    let data = json!({
        "status":"review", "valid_ms":millis(until), "review":handle,
        "decision":change.decision, "note":change.note,
    });
    session.result_decision.proposal = Some(Proposal {
        handle,
        change,
        review: review.clone(),
        review_until: *review_until,
        until,
        grant,
        share,
    });
    Ok(data)
}

/// The answer without a decision. Nothing was saved.
fn refused(result: &Outcome) -> Result<Value> {
    match result {
        Outcome::Conflict { result, .. } => {
            Ok(json!({"status":"conflict", "gone":result.is_none()}))
        }
        Outcome::Protected {} => Ok(status("protected")),
        _ => Err(Failure::Changed),
    }
}

async fn apply(session: &mut Session, home: &Path, proposal: Proposal) -> Result<Value> {
    if proposal.grant != grant_revision(session)? || proposal.until <= Instant::now() {
        return Ok(status("changed"));
    }
    // Whatever happens next, a further decision needs the current result.
    session.result_decision.opened = None;
    let action = Call::Apply {
        change: proposal.change,
        review: proposal.review,
        review_until: proposal.review_until,
    };
    let (share, limit) = (Some(proposal.share), Some(proposal.until));
    let reply = match exchange(session, home, share, action, limit).await? {
        Answer::Reply(reply, _) => *reply,
        Answer::Status(status) => return Ok(status),
    };
    match &reply.result {
        Outcome::Applied { record, replay, .. } => Ok(json!({
            "status":"saved", "replay":replay, "record":show_record(record),
        })),
        // An unexpected answer to a sent decision proves nothing.
        result => Ok(refused(result).unwrap_or_else(|_| status("uncertain"))),
    }
}

fn show_row(item: &str, row: &Row) -> Value {
    json!({
        "item":item, "title":row.title, "from":row.from,
        "updated_at":row.updated_at.to_string(), "open":row.requires_owner_acceptance,
    })
}

/// Revisions are text, because JavaScript would round them.
fn show_record(record: &Record) -> Value {
    json!({
        "revision":record.revision.to_string(), "decision":record.decision,
        "note":record.note, "decided_at":record.decided_at.to_string(),
        "receipt":record.receipt.to_string(),
    })
}

fn show_content(content: &Content) -> Value {
    match content {
        Content::Cycle {
            objective,
            criteria,
            verified_criteria,
            ..
        } => json!({
            "kind":"cycle", "objective":objective, "criteria":criteria,
            "verified_criteria":verified_criteria,
        }),
        Content::Contribution { from, output } => json!({
            "kind":"contribution", "from":from,
            "output":output.as_ref().map(|output| json!({
                "findings":output.findings, "limitations":output.limitations,
                "open_questions":output.open_questions,
                "checks":output.checks.iter().map(|check| json!({
                    "criterion":check.criterion, "outcome":check.outcome, "note":check.note,
                })).collect::<Vec<_>>(),
            })),
        }),
    }
}

#[cfg(test)]
mod tests {
    use harw_types::{ContentDigest, WorkId};

    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn record(revision: u64, note: Option<&str>) -> std::result::Result<Record, &'static str> {
        Ok(Record {
            revision: NonZeroU64::new(revision).ok_or("revision")?,
            result: Reference {
                digest: ContentDigest::of(b"private result"),
                revision: NonZeroU64::MIN,
            },
            decision: Decision::Accepted,
            note: note.map(str::to_owned),
            decided_at: Timestamp::UNIX_EPOCH,
            receipt: ContentDigest::of(b"receipt"),
        })
    }

    #[test]
    fn an_operation_never_carries_a_target_revision_or_host_token() {
        let read = |value| serde_json::from_value::<Operation>(value).is_ok();
        assert!(read(json!({"op":"list"})));
        assert!(read(json!({"op":"open","item":"handle"})));
        assert!(read(
            json!({"op":"preview","decision":"rejected","note":null})
        ));
        assert!(read(json!({"op":"apply","review":"handle"})));
        for refused in [
            json!({"op":"list","query":"text"}),
            json!({"op":"open","item":"handle","work":"job"}),
            json!({"op":"open","trigger":"daily","work":"job"}),
            json!({"op":"preview","decision":"merged","note":null}),
            json!({"op":"preview","decision":"accepted","note":null,"expected":1}),
            json!({"op":"apply","review":"handle","change":{}}),
            json!({"op":"apply","review":"handle","review_until":"1970-01-01T00:00:00Z"}),
        ] {
            assert!(!read(refused.clone()), "{refused}");
            assert!(!(SLOT.needs_device)(&refused));
        }
    }

    #[test]
    fn a_row_hides_its_identifiers_and_keeps_unknown_values_empty() -> TestResult {
        let row = Row {
            target: Target::Cycle {
                trigger: WorkId("private-trigger".into()),
                work: WorkId("private-work".into()),
            },
            title: None,
            from: None,
            updated_at: Timestamp::UNIX_EPOCH,
            requires_owner_acceptance: true,
        };
        let shown = show_row("handle", &row);
        assert!(shown["title"].is_null() && shown["from"].is_null());
        assert_eq!(
            (&shown["item"], &shown["open"]),
            (&json!("handle"), &json!(true))
        );
        assert!(!shown.to_string().contains("private"));

        let shown = show_record(&record(u64::MAX, None)?);
        assert_eq!(shown["revision"], u64::MAX.to_string());
        assert!(shown["note"].is_null() && shown.get("result").is_none());
        Ok(())
    }

    #[test]
    fn the_next_decision_follows_the_newest_one_of_any_result() -> TestResult {
        assert_eq!(newest(None, &[]), 0);
        let history = [record(4, None)?, record(3, None)?];
        assert_eq!(newest(None, &history), 4);
        assert_eq!(newest(Some(&record(5, None)?), &history), 5);
        Ok(())
    }

    #[test]
    fn a_refusal_says_whether_the_result_still_exists() -> TestResult {
        let conflict = |result| {
            refused(&Outcome::Conflict {
                result,
                decision_revision: 0,
            })
            .map_err(|failure| failure.state())
        };
        assert_eq!(conflict(None)?, json!({"status":"conflict","gone":true}));
        let present = Some(record(1, None)?.result);
        assert_eq!(
            conflict(present)?,
            json!({"status":"conflict","gone":false})
        );
        assert!(refused(&Outcome::Protected {}).is_ok_and(|value| value["status"] == "protected"));
        let other = Outcome::List {
            rows: Vec::new(),
            partial: false,
        };
        assert!(refused(&other).is_err());
        Ok(())
    }
}
