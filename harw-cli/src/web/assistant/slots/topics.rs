//! Research topics of the selected assistant. Saving a text decides no
//! hypothesis, and nothing here starts a check or grants network access, so no
//! operation needs a code from the enrolled device. Each change is previewed by
//! the host and sent once. Without an answer it stays uncertain. The bridge
//! keeps nothing between two calls.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harw_types::WorkId;
use harwness_sdk::{
    AssistantAutomationAction as Check, AssistantAutomationKind as Kind,
    AssistantAutomationRequest, AssistantAutomationResult as Checked, AssistantAutomationRow,
    AssistantEvidenceState as Evidence, AssistantRunOutcome as Run, AssistantRunRow,
    AssistantTopic, AssistantTopicChange as Change, AssistantTopicEdit as Edit, AssistantTopicRow,
    AssistantTopicsAction as Call, AssistantTopicsRequest, AssistantTopicsResult as Outcome,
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

/// `sharing` and every revision are the exact values of the answer before. For
/// `checks` and `runs` it is the one of the checks, `checks_sharing`.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Page {
        sharing: Option<String>,
        offset: u16,
        closed: bool,
    },
    Open {
        sharing: String,
        id: String,
    },
    Evidence {
        sharing: String,
        id: String,
        offset: u16,
    },
    Checks {
        sharing: Option<String>,
        offset: u16,
    },
    Runs {
        sharing: String,
        schedule: String,
        after: Option<String>,
    },
    Preview {
        sharing: String,
        /// Only a new topic has none. The bridge then creates it.
        id: Option<String>,
        expected: String,
        edit: Edit,
    },
    Apply {
        sharing: String,
        id: String,
        expected: String,
        edit: Edit,
        review: String,
        review_until: String,
    },
}

/// One checked request. The two calls never share a sharing revision.
enum Step {
    Topics(Option<NonZeroU64>, Call),
    Checks(Option<NonZeroU64>, Check),
}

impl Operation {
    fn step(self) -> Result<Step> {
        Ok(match self {
            Self::Page {
                sharing,
                offset,
                closed,
            } => Step::Topics(
                sharing.as_deref().map(revision).transpose()?,
                Call::Page { offset, closed },
            ),
            Self::Open { sharing, id } => {
                Step::Topics(Some(revision(&sharing)?), Call::Get { id })
            }
            Self::Evidence {
                sharing,
                id,
                offset,
            } => Step::Topics(Some(revision(&sharing)?), Call::Evidence { id, offset }),
            Self::Checks { sharing, offset } => Step::Checks(
                sharing.as_deref().map(revision).transpose()?,
                Check::Page { offset },
            ),
            Self::Runs {
                sharing,
                schedule,
                after,
            } => Step::Checks(
                Some(revision(&sharing)?),
                Check::Runs {
                    schedule,
                    after: after
                        .map(WorkId::try_from_str)
                        .transpose()
                        .map_err(|_| Failure::Invalid)?,
                },
            ),
            Self::Preview {
                sharing,
                id,
                expected,
                edit,
            } => {
                let expected = number(&expected)?;
                let id = match (id, expected, &edit) {
                    (None, 0, Edit::Save { .. }) => {
                        let random = token()?;
                        format!("topic-{}", random.get(..32).ok_or(Failure::Offline)?)
                    }
                    (Some(id), 1.., _) => id,
                    _ => return Err(Failure::Invalid),
                };
                Step::Topics(
                    Some(revision(&sharing)?),
                    Call::Preview {
                        change: Change { id, expected, edit },
                    },
                )
            }
            Self::Apply {
                sharing,
                id,
                expected,
                edit,
                review,
                review_until,
            } => {
                let expected = number(&expected)?;
                if expected == 0 && !matches!(edit, Edit::Save { .. }) {
                    return Err(Failure::Invalid);
                }
                let review_until = review_until
                    .parse::<Timestamp>()
                    .ok()
                    .filter(|until| until.to_string() == review_until)
                    .ok_or(Failure::Invalid)?;
                Step::Topics(
                    Some(revision(&sharing)?),
                    Call::Apply {
                        change: Change { id, expected, edit },
                        review,
                        review_until,
                    },
                )
            }
        })
    }
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before. A new topic starts at zero.
fn number(text: &str) -> Result<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| *number < u64::MAX && number.to_string() == text)
        .ok_or(Failure::Invalid)
}

fn revision(text: &str) -> Result<NonZeroU64> {
    NonZeroU64::new(number(text)?).ok_or(Failure::Invalid)
}

/// The host decides about the release, so this is only a candidate.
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
    Box::pin(visit(session, home, operation))
}

async fn visit(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    let step = serde_json::from_value::<Operation>(operation)
        .map_err(|_| Failure::Invalid)?
        .step()?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    match step {
        Step::Topics(sharing, call) => topics(session, home, grant, sharing, call).await,
        Step::Checks(sharing, call) => checks(session, home, grant, sharing, call).await,
    }
}

async fn topics(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Call,
) -> Result<Value> {
    let writes = call.writes();
    let change = match &call {
        Call::Preview { change } | Call::Apply { change, .. } => Some(change.clone()),
        Call::Page { .. } | Call::Get { .. } | Call::Evidence { .. } => None,
    };
    // An open message must be settled before another change.
    if change.is_some() && session.chat.pending() {
        return Err(Failure::Unknown);
    }
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    AssistantTopicsRequest {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        sharing_revision: sharing,
        action: call.clone(),
    }
    .validate()
    .map_err(|_| Failure::Invalid)?;
    let start = Instant::now();
    let reply = session
        .client
        .topics_if_current(&session.selection, grant, sharing, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            // A withdrawn grant still ends the view here. After a change the
            // page first has to learn that its effect is unknown.
            if !writes && matches!(reason, Failure::Denied | Failure::Unsupported) {
                session.refresh_permissions().await?;
            }
            return failed(writes, sharing.is_some(), reason).map(status);
        }
    };
    let sharing = reply.sharing_revision.to_string();
    let left = |until| lease(session, reply.checked_at, until, start);
    match &reply.result {
        Outcome::Topics { rows, next_offset } => Ok(json!({
            "status":"topics", "valid_ms":left(reply.expires_at)?, "writable":reply.writable,
            "sharing":sharing, "rows":rows.iter().map(show_row).collect::<Vec<_>>(),
            "next":next_offset,
        })),
        Outcome::Topic { topic } => Ok(json!({
            "status":"topic", "valid_ms":left(reply.expires_at)?, "writable":reply.writable,
            "sharing":sharing, "topic":show_topic(topic),
        })),
        Outcome::Evidence {
            id,
            revision,
            rows,
            next_offset,
        } => Ok(json!({
            "status":"evidence", "valid_ms":left(reply.expires_at)?, "sharing":sharing,
            "id":id, "revision":revision.to_string(), "next":next_offset,
            "rows":rows.iter().map(|row| json!({
                "hypothesis":row.hypothesis, "stance":row.stance,
                // Null means that the host no longer names the source.
                "url":row.url, "observed_at":row.observed_at.to_string(), "state":row.state,
            })).collect::<Vec<_>>(),
        })),
        Outcome::Review {
            review,
            review_until,
        } => {
            let change = change.ok_or(Failure::Changed)?;
            Ok(json!({
                "status":"review", "valid_ms":left(reply.expires_at.min(*review_until))?,
                "sharing":sharing, "id":change.id, "expected":change.expected.to_string(),
                "edit":change.edit, "review":review, "review_until":review_until.to_string(),
            }))
        }
        Outcome::Applied {
            revision,
            current_revision,
            replay,
            ..
        } => Ok(json!({
            "status":"applied", "replay":replay, "newer":current_revision > revision,
        })),
        Outcome::Conflict {
            current_revision, ..
        } => Ok(json!({
            "status":"conflict", "current":current_revision.map(|number| number.to_string()),
        })),
        Outcome::Protected { .. } => Ok(status("protected")),
    }
}

/// Finished checks have their own release. Without it a topic stays usable.
async fn checks(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Check,
) -> Result<Value> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    AssistantAutomationRequest {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        sharing_revision: sharing,
        action: call.clone(),
    }
    .validate()
    .map_err(|_| Failure::Invalid)?;
    let start = Instant::now();
    let reply = session
        .client
        .automation_if_current(&session.selection, grant, sharing, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            if matches!(reason, Failure::Denied | Failure::Unsupported) {
                session.refresh_permissions().await?;
            }
            return checks_failed(reason).map(status);
        }
    };
    let left = lease(session, reply.checked_at, reply.expires_at, start)?;
    let sharing = reply.sharing_revision.to_string();
    match &reply.result {
        Checked::Schedules { rows, next_offset } => Ok(json!({
            "status":"checks", "valid_ms":left, "checks_sharing":sharing,
            "rows":rows.iter().filter_map(show_check).collect::<Vec<_>>(), "next":next_offset,
        })),
        Checked::Runs {
            schedule,
            rows,
            next,
        } => Ok(json!({
            "status":"runs", "valid_ms":left, "checks_sharing":sharing, "schedule":schedule,
            "rows":rows.iter().filter_map(show_run).collect::<Vec<_>>(),
            "next":next.as_ref().map(WorkId::as_str),
        })),
        // Nothing here changes or saves a check.
        _ => Err(Failure::Changed),
    }
}

fn status(name: &'static str) -> Value {
    json!({"status":name})
}

fn show_row(row: &AssistantTopicRow) -> Value {
    json!({
        "id":row.id, "revision":row.revision.to_string(), "title":row.title, "state":row.state,
        "updated_at":row.updated_at.to_string(),
        "next_review_at":row.next_review_at.map(|at| at.to_string()),
        "questions":row.questions, "hypotheses":row.hypotheses, "evidence":row.evidence,
        "needs_review":row.needs_review,
    })
}

fn show_topic(topic: &AssistantTopic) -> Value {
    json!({
        "row":show_row(&topic.row), "objective":topic.objective, "questions":topic.questions,
        "hypotheses":topic.hypotheses.iter().map(|row| json!({
            "id":row.id, "statement":row.statement, "status":row.status, "reason":row.reason,
            "reviewed_at":row.reviewed_at.map(|at| at.to_string()),
            "supporting":row.supporting, "opposing":row.opposing, "unavailable":row.unavailable,
            "needs_review":row.needs_review,
            "proposal":row.proposal.as_ref().map(|proposal| json!({
                "status":proposal.status, "reason":proposal.reason,
                "proposed_at":proposal.proposed_at.to_string(),
            })),
            "history":row.history.iter().map(|step| json!({
                "status":step.status, "reason":step.reason, "at":step.at.to_string(), "by":step.by,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "baseline":topic.baseline, "gaps":topic.gaps, "stopping":topic.stopping,
    })
}

/// Only research can serve as evidence. The page can be empty and still have
/// a next one.
fn show_check(row: &AssistantAutomationRow) -> Option<Value> {
    (row.kind == Kind::Research).then(|| {
        json!({
            "schedule":row.id, "url":row.url, "term":row.term,
            "last_run_at":row.last_run_at.map(|at| at.to_string()),
        })
    })
}

/// Only an observation whose evidence is still available.
fn show_run(row: &AssistantRunRow) -> Option<Value> {
    match &row.outcome {
        Run::Measured {
            url,
            observed_at,
            evidence: Evidence::Available,
            excerpt,
            ..
        } => Some(json!({
            "run":row.work.as_str(), "url":url, "observed_at":observed_at.to_string(),
            "excerpt":excerpt,
        })),
        _ => None,
    }
}

/// The milliseconds that remain for one answer.
fn lease(
    session: &Session,
    checked: Timestamp,
    expires: Timestamp,
    start: Instant,
) -> Result<u128> {
    // A late answer closes this page only, never the login.
    let until = grant_deadline(start, checked, expires)
        .map_err(|_| Failure::Page)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now()).as_millis();
    if left == 0 {
        return Err(Failure::Page);
    }
    Ok(left)
}

/// A missing function must neither end the login nor close the conversation,
/// and a change without an answer may have taken effect. The host refuses a
/// further step when its release has changed.
fn failed(writes: bool, continues: bool, reason: Failure) -> Result<&'static str> {
    match reason {
        _ if writes => Ok("uncertain"),
        Failure::Denied if continues => Ok("conflict"),
        Failure::Denied | Failure::Unsupported | Failure::Invalid => Ok("unavailable"),
        _ => Err(reason),
    }
}

fn checks_failed(reason: Failure) -> Result<&'static str> {
    match reason {
        Failure::Denied | Failure::Unsupported | Failure::Invalid | Failure::Offline => {
            Ok("checks_unavailable")
        }
        _ => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value) -> Result<Step> {
        serde_json::from_value::<Operation>(value)
            .map_err(|_| Failure::Invalid)?
            .step()
    }

    fn save() -> Value {
        json!({"kind":"save", "content":{"title":"Rail strike", "objective":"Find out"}})
    }

    #[test]
    fn revisions_and_operations_are_strict() {
        assert!(matches!(
            parse(json!({"op":"page","sharing":null,"offset":0,"closed":true})),
            Ok(Step::Topics(None, Call::Page { offset: 0, closed: true }))
        ));
        assert!(matches!(
            parse(json!({"op":"open","sharing":"3","id":"rail"})),
            Ok(Step::Topics(Some(sharing), Call::Get { id })) if sharing.get() == 3 && id == "rail"
        ));
        assert!(matches!(
            parse(json!({"op":"runs","sharing":"9","schedule":"daily","after":null})),
            Ok(Step::Checks(Some(_), Check::Runs { after: None, .. }))
        ));
        for invalid in [
            json!({"op":"page","sharing":"03","offset":0,"closed":false}),
            json!({"op":"page","sharing":"0","offset":0,"closed":false}),
            json!({"op":"page","sharing":3,"offset":0,"closed":false}),
            json!({"op":"page","sharing":null,"offset":0,"closed":false,"extra":1}),
            json!({"op":"open","sharing":null,"id":"rail"}),
            json!({"op":"evidence","sharing":"3","id":"rail","offset":-1}),
            json!({"op":"save_result","sharing":"3","schedule":"daily","run":"one"}),
            Value::Null,
        ] {
            assert!(matches!(parse(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn only_a_new_text_gets_an_id_here() {
        let preview = |id: Value, expected: &str, edit: Value| {
            parse(json!({"op":"preview","sharing":"3","id":id,"expected":expected,"edit":edit}))
        };
        let Ok(Step::Topics(_, Call::Preview { change })) = preview(Value::Null, "0", save())
        else {
            panic!("a new topic must be previewed");
        };
        assert!(change.expected == 0 && change.id.starts_with("topic-") && change.id.len() == 38);
        assert!(matches!(
            preview(json!("rail"), "4", save()),
            Ok(Step::Topics(_, Call::Preview { change })) if change.id == "rail" && change.expected == 4
        ));
        let pause = json!({"kind":"set_state","state":"paused"});
        for (id, expected, edit) in [
            (Value::Null, "0", pause.clone()),
            (Value::Null, "4", save()),
            (json!("rail"), "0", save()),
            (json!("rail"), "0", pause),
            (json!("rail"), "04", save()),
        ] {
            assert!(matches!(
                preview(id, expected, edit),
                Err(Failure::Invalid)
            ));
        }
    }

    #[test]
    fn evidence_needs_a_side_exactly_with_a_hypothesis() {
        let valid = |edit: Value| -> std::result::Result<bool, serde_json::Error> {
            let request: AssistantTopicsRequest = serde_json::from_value(json!({
                "instance": {
                    "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                    "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
                },
                "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
                "config_revision":5, "grant_revision":2, "sharing_revision":7,
                "action":{"kind":"preview","change":{"id":"rail","expected":4,"edit":edit}},
            }))?;
            Ok(request.validate().is_ok())
        };
        let base = json!({"kind":"add_evidence","schedule":"daily","run":WorkId::new()});
        let with = |hypothesis: Option<&str>, stance: Option<&str>| {
            let mut edit = base.clone();
            edit["hypothesis"] = json!(hypothesis);
            edit["stance"] = json!(stance);
            edit
        };
        assert!(matches!(valid(with(Some("one"), Some("for"))), Ok(true)));
        assert!(matches!(valid(with(None, None)), Ok(true)));
        assert!(matches!(valid(with(None, Some("for"))), Ok(false)));
        assert!(matches!(valid(with(Some("one"), None)), Ok(false)));
    }

    #[test]
    fn an_apply_repeats_the_exact_review_and_needs_no_device_code() {
        let apply = |until: &str| {
            json!({
                "op":"apply", "sharing":"3", "id":"rail", "expected":"4", "edit":save(),
                "review":"ab".repeat(32), "review_until":until,
            })
        };
        let exact = "2026-05-01T10:00:00.123456789Z";
        assert!(matches!(
            parse(apply(exact)),
            Ok(Step::Topics(Some(_), Call::Apply { review_until, .. }))
                if review_until.to_string() == exact
        ));
        for wrong in ["2026-05-01T12:00:00+02:00", "soon", ""] {
            assert!(matches!(parse(apply(wrong)), Err(Failure::Invalid)));
        }
        for operation in [apply(exact), json!({"op":"preview"}), Value::Null] {
            assert!(!(SLOT.needs_device)(&operation));
        }
    }

    #[test]
    fn a_lost_change_is_uncertain_and_a_missing_function_only_a_status() {
        for reason in [Failure::Offline, Failure::Denied, Failure::Busy] {
            assert!(matches!(failed(true, true, reason), Ok("uncertain")));
        }
        assert!(matches!(
            failed(false, true, Failure::Denied),
            Ok("conflict")
        ));
        for reason in [Failure::Denied, Failure::Unsupported, Failure::Invalid] {
            assert!(matches!(failed(false, false, reason), Ok("unavailable")));
        }
        assert!(matches!(
            failed(false, true, Failure::Offline),
            Err(Failure::Offline)
        ));
        assert!(matches!(
            checks_failed(Failure::Denied),
            Ok("checks_unavailable")
        ));
        assert!(matches!(checks_failed(Failure::Busy), Err(Failure::Busy)));
    }

    #[test]
    fn an_unknown_value_stays_null() -> std::result::Result<(), serde_json::Error> {
        let row: AssistantTopicRow = serde_json::from_value(json!({
            "id":"rail", "revision":9_007_199_254_740_993_u64, "title":"Rail strike",
            "state":"active", "updated_at":"2026-05-01T10:00:00Z", "questions":0, "hypotheses":0,
            "evidence":0, "needs_review":false,
        }))?;
        let shown = show_row(&row);
        assert!(shown["next_review_at"].is_null());
        assert_eq!(shown["revision"], "9007199254740993");
        assert_eq!(shown["evidence"], 0);
        Ok(())
    }
}
