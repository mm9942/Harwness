//! Sources the assistant keeps an eye on. A watch reads only state, title and
//! times the owner may already see, so no operation needs a code from the
//! enrolled device. Each change is previewed by the host and sent once.
//! Without an answer it stays uncertain. The bridge keeps nothing between two
//! calls.

use std::{
    num::{NonZeroU16, NonZeroU64},
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    ASSISTANT_WATCHES_PAGE, AssistantWatchChange as Change, AssistantWatchPredicate as Predicate,
    AssistantWatchRow, AssistantWatchSource as Source, AssistantWatchesAction as Call,
    AssistantWatchesRequest, AssistantWatchesResult as Outcome,
};
use jiff::{SignedDuration, Timestamp};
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
const MAX_DAYS: u16 = 365;

/// `sharing` and every revision are the exact values of the answer before.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Page {
        sharing: Option<String>,
        after: Option<String>,
    },
    Preview {
        sharing: String,
        change: Wanted,
    },
    Apply {
        sharing: String,
        change: Exact,
        review: String,
        review_until: String,
    },
}

/// The bridge names a new watch and counts its days from the host clock.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wanted {
    Create {
        source: Source,
        predicate: Predicate,
        days: u16,
        max_events: Option<NonZeroU16>,
    },
    Remove {
        id: String,
        expected: String,
    },
}

/// The change of the review, sent back without any difference.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Exact {
    Create {
        id: String,
        source: Source,
        predicate: Predicate,
        expires_at: String,
        max_events: Option<NonZeroU16>,
    },
    Remove {
        id: String,
        expected: String,
    },
}

impl Operation {
    fn call(self, clock: Timestamp) -> Result<(Option<NonZeroU64>, Call)> {
        Ok(match self {
            Self::Page { sharing, after } => (
                sharing.as_deref().map(revision).transpose()?,
                Call::Page {
                    after,
                    limit: ASSISTANT_WATCHES_PAGE,
                },
            ),
            Self::Preview { sharing, change } => {
                let change = match change {
                    Wanted::Create {
                        source,
                        predicate,
                        days,
                        max_events,
                    } => {
                        let random = token()?;
                        Change::Create {
                            id: format!("watch-{}", random.get(..32).ok_or(Failure::Offline)?),
                            source,
                            predicate,
                            expires_at: Some(ends_at(clock, days)?),
                            max_events,
                        }
                    }
                    Wanted::Remove { id, expected } => removal(id, &expected)?,
                };
                (Some(revision(&sharing)?), Call::Preview { change })
            }
            Self::Apply {
                sharing,
                change,
                review,
                review_until,
            } => {
                let change = match change {
                    Exact::Create {
                        id,
                        source,
                        predicate,
                        expires_at,
                        max_events,
                    } => Change::Create {
                        id,
                        source,
                        predicate,
                        expires_at: Some(time(&expires_at)?),
                        max_events,
                    },
                    Exact::Remove { id, expected } => removal(id, &expected)?,
                };
                (
                    Some(revision(&sharing)?),
                    Call::Apply {
                        change,
                        review,
                        review_until: time(&review_until)?,
                    },
                )
            }
        })
    }
}

fn removal(id: String, expected: &str) -> Result<Change> {
    Ok(Change::Remove {
        id,
        expected: revision(expected)?.get(),
    })
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before.
fn revision(text: &str) -> Result<NonZeroU64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| *number < u64::MAX && number.to_string() == text)
        .and_then(NonZeroU64::new)
        .ok_or(Failure::Invalid)
}

fn time(text: &str) -> Result<Timestamp> {
    text.parse::<Timestamp>()
        .ok()
        .filter(|time| time.to_string() == text)
        .ok_or(Failure::Invalid)
}

/// Whole seconds from the clock of the host.
fn ends_at(clock: Timestamp, days: u16) -> Result<Timestamp> {
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(Failure::Invalid);
    }
    Timestamp::from_second(clock.as_second())
        .and_then(|clock| clock.checked_add(SignedDuration::from_hours(i64::from(days) * 24)))
        .map_err(|_| Failure::Invalid)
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
    let operation =
        serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let permissions = session.permissions.as_ref().ok_or(Failure::Unsupported)?;
    let grant = permissions.grant_revision;
    let (sharing, call) = operation.call(permissions.checked_at)?;
    let writes = call.writes();
    let change = match &call {
        Call::Preview { change } | Call::Apply { change, .. } => Some(change.clone()),
        Call::Page { .. } => None,
    };
    // An open message must be settled before another change.
    if change.is_some() && session.chat.pending() {
        return Err(Failure::Unknown);
    }
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    AssistantWatchesRequest {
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
        .watches_if_current(&session.selection, grant, sharing, call, || {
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
        Outcome::Page { rows, next, total } => Ok(json!({
            "status":"watches", "valid_ms":left(reply.expires_at)?, "writable":reply.writable,
            "sharing":sharing, "rows":rows.iter().map(show_row).collect::<Vec<_>>(),
            // Null means that the host does not know the total.
            "next":next, "total":total,
        })),
        Outcome::Review {
            review,
            review_until,
            label,
        } => {
            let change = change.ok_or(Failure::Changed)?;
            Ok(json!({
                "status":"review", "valid_ms":left(reply.expires_at.min(*review_until))?,
                "sharing":sharing, "change":show_change(&change), "label":label,
                "review":review, "review_until":review_until.to_string(),
            }))
        }
        // A final answer has no lease: a late one is still an answer.
        Outcome::Applied { row } => Ok(json!({"status":"created", "row":show_row(row)})),
        Outcome::Removed { .. } => Ok(status("removed")),
        Outcome::LimitReached => Ok(status("limit_reached")),
        Outcome::Conflict => Ok(status("conflict")),
        Outcome::Protected => Ok(status("protected")),
    }
}

fn status(name: &'static str) -> Value {
    json!({"status":name})
}

/// The handle of a work entry is of no use on a list, so it stays here.
fn show_source(source: &Source) -> Value {
    match source {
        Source::Work { .. } => json!({"kind":"work"}),
        source => json!(source),
    }
}

fn show_row(row: &AssistantWatchRow) -> Value {
    let time = |time: Option<Timestamp>| time.map(|time| time.to_string());
    json!({
        "id":row.id, "revision":row.revision.to_string(), "source":show_source(&row.source),
        "predicate":row.predicate, "label":row.label, "status":row.status,
        "freshness":row.freshness, "last_verified_at":time(row.last_verified_at),
        "gap":row.gap.map(|gap| json!({"reason":gap.reason, "since":gap.since.to_string()})),
        "events":row.events, "last_event_at":time(row.last_event_at),
        "expires_at":time(row.expires_at), "max_events":row.max_events,
    })
}

/// Exactly what `apply` expects again.
fn show_change(change: &Change) -> Value {
    match change {
        Change::Create {
            id,
            source,
            predicate,
            expires_at,
            max_events,
        } => json!({
            "kind":"create", "id":id, "source":source, "predicate":predicate,
            "expires_at":expires_at.map(|time| time.to_string()), "max_events":max_events,
        }),
        Change::Remove { id, expected } => json!({
            "kind":"remove", "id":id, "expected":expected.to_string(),
        }),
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

#[cfg(test)]
mod tests {
    use super::*;

    const EXACT: &str = "2026-05-08T10:00:00Z";

    fn parse(value: Value) -> Result<(Option<NonZeroU64>, Call)> {
        let clock = "2026-05-01T10:00:00.987654321Z"
            .parse::<Timestamp>()
            .map_err(|_| Failure::Invalid)?;
        serde_json::from_value::<Operation>(value)
            .map_err(|_| Failure::Invalid)?
            .call(clock)
    }

    fn create(days: u16) -> Value {
        json!({
            "kind":"create", "source":{"kind":"job","job":"nightly"},
            "predicate":{"kind":"events","on":["completed","failed"]}, "days":days, "max_events":1,
        })
    }

    #[test]
    fn revisions_and_operations_are_strict() {
        assert!(matches!(
            parse(json!({"op":"page","sharing":null,"after":null})),
            Ok((None, Call::Page { after: None, limit: ASSISTANT_WATCHES_PAGE }))
        ));
        assert!(matches!(
            parse(json!({"op":"page","sharing":"3","after":"next"})),
            Ok((Some(sharing), Call::Page { after: Some(_), .. })) if sharing.get() == 3
        ));
        let remove = |expected: Value| {
            json!({"op":"preview","sharing":"3","change":{"kind":"remove","id":"one","expected":expected}})
        };
        assert!(matches!(
            parse(remove(json!("4"))),
            Ok((_, Call::Preview { change: Change::Remove { expected: 4, .. } }))
        ));
        for invalid in [
            json!({"op":"page","sharing":"03","after":null}),
            json!({"op":"page","sharing":"0","after":null}),
            json!({"op":"page","sharing":3,"after":null}),
            json!({"op":"page","sharing":null,"after":null,"limit":99}),
            json!({"op":"preview","sharing":null,"change":create(7)}),
            remove(json!("0")),
            remove(json!("04")),
            remove(json!(4)),
            remove(json!(u64::MAX.to_string())),
            Value::Null,
        ] {
            assert!(matches!(parse(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn a_new_watch_gets_its_name_and_a_whole_second_of_the_host_here() {
        let preview = |days| parse(json!({"op":"preview","sharing":"3","change":create(days)}));
        let Ok((_, Call::Preview { change })) = preview(7) else {
            panic!("a new watch must be previewed");
        };
        let Change::Create {
            id,
            expires_at: Some(expires_at),
            max_events,
            ..
        } = change
        else {
            panic!("a new watch must have an end");
        };
        assert!(id.starts_with("watch-") && id.len() == 38);
        assert_eq!(expires_at.to_string(), EXACT);
        assert_eq!(max_events.map(NonZeroU16::get), Some(1));
        for days in [0, MAX_DAYS + 1, u16::MAX] {
            assert!(matches!(preview(days), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn an_apply_repeats_the_exact_review_and_needs_no_device_code() {
        let Ok((_, Call::Preview { change })) =
            parse(json!({"op":"preview","sharing":"3","change":create(7)}))
        else {
            panic!("a new watch must be previewed");
        };
        let apply = |shown: Value, until: &str| {
            json!({
                "op":"apply", "sharing":"3", "change":shown, "review":"ab".repeat(32),
                "review_until":until,
            })
        };
        let exact = "2026-05-01T10:01:00.123456789Z";
        let shown = show_change(&change);
        assert!(matches!(
            parse(apply(shown.clone(), exact)),
            Ok((Some(_), Call::Apply { change: sent, review_until, .. }))
                if sent == change && review_until.to_string() == exact
        ));
        for wrong in ["2026-05-01T12:00:00+02:00", "soon", ""] {
            assert!(matches!(
                parse(apply(shown.clone(), wrong)),
                Err(Failure::Invalid)
            ));
            let mut other = shown.clone();
            other["expires_at"] = json!(wrong);
            assert!(matches!(
                parse(apply(other, exact)),
                Err(Failure::Invalid)
            ));
        }
        for operation in [apply(shown, exact), json!({"op":"preview"}), Value::Null] {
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
    }

    #[test]
    fn an_unknown_value_stays_null_and_a_work_handle_stays_here()
    -> std::result::Result<(), serde_json::Error> {
        let row: AssistantWatchRow = serde_json::from_value(json!({
            "id":"one", "revision":9_007_199_254_740_993_u64,
            "source":{"kind":"work","work":"private-handle"},
            "predicate":{"kind":"events","on":["completed"]}, "status":"active",
            "freshness":"unverified", "events":0, "max_events":1,
        }))?;
        let shown = show_row(&row);
        assert_eq!(shown["revision"], "9007199254740993");
        assert_eq!(shown["events"], 0);
        for unknown in ["label", "last_verified_at", "gap", "last_event_at", "expires_at"] {
            assert!(shown[unknown].is_null());
        }
        assert!(!shown.to_string().contains("private-handle"));
        Ok(())
    }
}
