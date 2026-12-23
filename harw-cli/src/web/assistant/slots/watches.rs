//! Sources the assistant keeps an eye on. A watch reads only state, title and
//! times the owner may already see, so no operation needs a code from the
//! enrolled device. Each change is previewed by the host and sent once; only a
//! request for which another server is still being asked may come again,
//! unchanged. Without an answer it stays uncertain. The bridge keeps nothing
//! between two calls.

use std::{
    num::{NonZeroU16, NonZeroU64},
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    ASSISTANT_WATCHES_PAGE, AssistantWatchChange as Change,
    AssistantWatchDecisionsAction as Decide, AssistantWatchDecisionsChange as Switch,
    AssistantWatchDecisionsResult as Decided, AssistantWatchDecisionsStatus as DecisionsStatus,
    AssistantWatchDecisionsTerms, AssistantWatchPredicate as Predicate, AssistantWatchRefusal,
    AssistantWatchRow, AssistantWatchSource as Source, AssistantWatchesAction as Call,
    AssistantWatchesReply, AssistantWatchesRequest, AssistantWatchesResult as Outcome, SdkError,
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
/// The list does not wait longer for the decisions beside it.
const DECISIONS_TIME: Duration = Duration::from_secs(20);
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
    /// The exact new watch of an earlier preview, asked once more.
    Again {
        id: String,
        source: Source,
        predicate: Predicate,
        expires_at: String,
        max_events: Option<NonZeroU16>,
    },
    /// The switch for the decisions after an event.
    Decisions {
        change: Switch,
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
    /// The switch for the decisions after an event.
    Decisions {
        change: Switch,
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
                let call = match change {
                    Wanted::Create {
                        source,
                        predicate,
                        days,
                        max_events,
                    } => {
                        let random = token()?;
                        Call::Preview {
                            change: Change::Create {
                                id: format!("watch-{}", random.get(..32).ok_or(Failure::Offline)?),
                                source,
                                predicate,
                                expires_at: Some(ends_at(clock, days)?),
                                max_events,
                            },
                        }
                    }
                    Wanted::Remove { id, expected } => Call::Preview {
                        change: removal(id, &expected)?,
                    },
                    Wanted::Again {
                        id,
                        source,
                        predicate,
                        expires_at,
                        max_events,
                    } => Call::Preview {
                        change: Change::Create {
                            id,
                            source,
                            predicate,
                            expires_at: Some(time(&expires_at)?),
                            max_events,
                        },
                    },
                    Wanted::Decisions { change } => Call::Decisions {
                        action: Decide::Preview { change },
                    },
                };
                (Some(revision(&sharing)?), call)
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
                    Exact::Decisions { change } => {
                        let action = Decide::Apply {
                            change,
                            review,
                            review_until: time(&review_until)?,
                        };
                        return Ok((Some(revision(&sharing)?), Call::Decisions { action }));
                    }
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
    let operation = serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let permissions = session.permissions.as_ref().ok_or(Failure::Unsupported)?;
    let grant = permissions.grant_revision;
    let (sharing, call) = operation.call(permissions.checked_at)?;
    let writes = call.writes();
    let first = matches!(call, Call::Page { after: None, .. });
    let change = match &call {
        Call::Preview { change } | Call::Apply { change, .. } => Some(change.clone()),
        Call::Page { .. } | Call::Decisions { .. } => None,
    };
    let switch = match &call {
        Call::Decisions {
            action: Decide::Preview { change } | Decide::Apply { change, .. },
        } => Some(change.clone()),
        _ => None,
    };
    // An open message must be settled before another change.
    if (change.is_some() || switch.is_some()) && session.chat.pending() {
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
    if lapsed(&call, Timestamp::now()) {
        return Ok(status("decisions_conflict"));
    }
    let elsewhere = asks_elsewhere(&call);
    // A repeat may arrive after the review. Nothing is sent, so this is certain.
    if elsewhere
        && matches!(&call, Call::Apply { review_until, .. } if Timestamp::now() >= *review_until)
    {
        return Ok(status("conflict"));
    }
    let start = Instant::now();
    let reply = ask(session, home, grant, sharing, call).await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            // Nothing was written yet, so the page repeats the same request.
            if elsewhere && matches!(reason, Failure::Busy) {
                return Ok(json!({
                    "status":"asking", "sharing":sharing.map(|sharing| sharing.to_string()),
                    "change":change.as_ref().map(show_change),
                }));
            }
            // A withdrawn grant still ends the view here. After a change the
            // page first has to learn that its effect is unknown.
            if !writes && matches!(reason, Failure::Denied | Failure::Unsupported) {
                session.refresh_permissions().await?;
            }
            return failed(writes, sharing.is_some(), reason).map(status);
        }
    };
    let sharing = reply.sharing_revision.to_string();
    if let Outcome::Page { rows, next, total } = &reply.result {
        let left = lease(session, reply.checked_at, reply.expires_at, start)?;
        let (decisions, end) = if first {
            // The list has to outlast this second read.
            let within = u64::try_from(left / 2).map_or(DECISIONS_TIME, Duration::from_millis);
            let within = within.min(DECISIONS_TIME);
            read_decisions(session, home, (grant, reply.sharing_revision), within).await
        } else {
            (Value::Null, None)
        };
        let left = lease(session, reply.checked_at, reply.expires_at, start)?;
        // The second read took time, and its answer may end earlier.
        let (decisions, valid) = match end.map(|(checked, expires, start)| {
            lease(session, checked, expires, start).map(|end| end.min(left))
        }) {
            Some(Ok(valid)) => (decisions, valid),
            Some(Err(_)) => (json!("unread"), left),
            None => (decisions, left),
        };
        return Ok(json!({
            "status":"watches", "valid_ms":valid, "writable":reply.writable,
            "sharing":sharing, "rows":rows.iter().map(show_row).collect::<Vec<_>>(),
            // Null means that the host does not know the total.
            "next":next, "total":total, "decisions":decisions,
        }));
    }
    let left = |until| lease(session, reply.checked_at, until, start);
    match &reply.result {
        // Answered above.
        Outcome::Page { .. } => Err(Failure::Changed),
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
        Outcome::Protected { reason } => Ok(protected(*reason)),
        Outcome::Decisions { result } => match &**result {
            Decided::Review {
                review,
                review_until,
                terms,
            } => {
                let change = switch.ok_or(Failure::Changed)?;
                Ok(json!({
                    "status":"decisions_review",
                    "valid_ms":left(reply.expires_at.min(*review_until))?, "sharing":sharing,
                    "change":show_switch(&change), "terms":terms.as_ref().map(show_terms),
                    "review":review, "review_until":review_until.to_string(),
                }))
            }
            Decided::Applied { status: applied } => {
                Ok(json!({"status":"decisions_applied", "decisions":show_decisions(applied)}))
            }
            Decided::Conflict {} => Ok(status("decisions_conflict")),
            Decided::Protected {} => Ok(status("decisions_protected")),
            // Only the first page asks for it.
            Decided::Status { .. } => Err(Failure::Changed),
        },
    }
}

/// One request while this login, its grant and its device still hold.
async fn ask(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Call,
) -> std::result::Result<AssistantWatchesReply, SdkError> {
    session
        .client
        .watches_if_current(&session.selection, grant, sharing, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await
}

/// Whether Busy for this request means that another server is being asked. The
/// host answers so before any write.
fn asks_elsewhere(call: &Call) -> bool {
    let (Call::Preview { change } | Call::Apply { change, .. }) = call else {
        return false;
    };
    matches!(
        change,
        Change::Create { source, .. }
            if source.node().is_some() && !matches!(source, Source::Node { .. })
    )
}

/// The client library checks the end of a review only for the change of a
/// watch. Before the call it is certain that nothing was changed.
fn lapsed(call: &Call, now: Timestamp) -> bool {
    matches!(
        call,
        Call::Decisions { action: Decide::Apply { review_until, .. } } if now >= *review_until
    )
}

/// The decisions beside the first page. An older host gives null and any other
/// failure "unread", which is never shown as switched off. Neither one reaches
/// the list, the grant or the login.
async fn read_decisions(
    session: &mut Session,
    home: &Path,
    (grant, sharing): (NonZeroU64, NonZeroU64),
    within: Duration,
) -> (Value, Option<(Timestamp, Timestamp, Instant)>) {
    let call = Call::Decisions {
        action: Decide::Status {},
    };
    let start = Instant::now();
    let reply = tokio::time::timeout(within, ask(session, home, grant, Some(sharing), call))
        .await
        .map(|reply| reply.map_err(Failure::from));
    match reply {
        Ok(Ok(reply)) => match &reply.result {
            Outcome::Decisions { result } => match &**result {
                Decided::Status { status } => {
                    let mut shown = show_decisions(status);
                    shown["writable"] = json!(reply.writable);
                    (shown, Some((reply.checked_at, reply.expires_at, start)))
                }
                _ => (json!("unread"), None),
            },
            _ => (json!("unread"), None),
        },
        Ok(Err(Failure::Unsupported)) => (Value::Null, None),
        Ok(Err(_)) | Err(_) => (json!("unread"), None),
    }
}

fn status(name: &'static str) -> Value {
    json!({"status":name})
}

/// Only a source on another server has a reason.
fn protected(reason: Option<AssistantWatchRefusal>) -> Value {
    let mut shown = status("protected");
    if let Some(why) = reason {
        shown["reason"] = json!(why);
    }
    shown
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

/// Exactly what `apply` expects again.
fn show_switch(change: &Switch) -> Value {
    json!({"kind":"decisions", "change":change})
}

fn show_terms(terms: &AssistantWatchDecisionsTerms) -> Value {
    json!({
        "time_zone":terms.time_zone, "provider":terms.model.provider,
        "model":terms.model.model, "effort":terms.model.effort,
    })
}

/// A switch of null is off. An unknown use stays null and is never zero. The
/// ID of a watch and the time of the next decision stay here.
fn show_decisions(status: &DecisionsStatus) -> Value {
    json!({
        "switch":status.switch.as_ref().map(|switch| json!({
            "limits":switch.limits, "time_zone":switch.time_zone,
            "used_today":switch.used_today, "waits_for":switch.waits_for,
        })),
        "recent":status.recent.iter().map(|row| json!({
            "at":row.at.to_string(), "kind":row.kind, "reason":row.reason,
            "missing":row.missing, "outcome":row.outcome,
        })).collect::<Vec<_>>(),
    })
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
            Ok((
                None,
                Call::Page {
                    after: None,
                    limit: ASSISTANT_WATCHES_PAGE
                }
            ))
        ));
        assert!(matches!(
            parse(json!({"op":"page","sharing":"3","after":"next"})),
            Ok((Some(sharing), Call::Page { after: Some(_), .. })) if sharing.get() == 3
        ));
        let remove = |expected: Value| json!({"op":"preview","sharing":"3","change":{"kind":"remove","id":"one","expected":expected}});
        assert!(matches!(
            parse(remove(json!("4"))),
            Ok((
                _,
                Call::Preview {
                    change: Change::Remove { expected: 4, .. }
                }
            ))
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
            assert!(matches!(parse(apply(other, exact)), Err(Failure::Invalid)));
        }
        for operation in [apply(shown, exact), json!({"op":"preview"}), Value::Null] {
            assert!(!(SLOT.needs_device)(&operation));
        }
    }

    #[test]
    fn a_waiting_preview_is_repeated_with_the_same_change() {
        let wanted = json!({
            "kind":"create", "source":{"kind":"job","node":"laptop","job":"nightly"},
            "predicate":{"kind":"events","on":["completed"]}, "days":7, "max_events":null,
        });
        let Ok((_, call)) = parse(json!({"op":"preview","sharing":"3","change":wanted})) else {
            panic!("a new watch must be previewed");
        };
        assert!(asks_elsewhere(&call));
        let Call::Preview { change } = call else {
            panic!("a new watch must be previewed");
        };
        let mut again = show_change(&change);
        again["kind"] = json!("again");
        let Ok((_, call)) = parse(json!({"op":"preview","sharing":"3","change":again})) else {
            panic!("the same watch must be previewed again");
        };
        assert!(asks_elsewhere(&call));
        assert!(matches!(call, Call::Preview { change: sent } if sent == change));
        for source in [
            json!({"kind":"job","job":"nightly"}),
            json!({"kind":"node","node":"laptop"}),
        ] {
            let mut local = wanted.clone();
            local["source"] = source;
            let Ok((_, call)) = parse(json!({"op":"preview","sharing":"3","change":local})) else {
                panic!("a new watch must be previewed");
            };
            assert!(!asks_elsewhere(&call));
        }
        let remove = json!({"kind":"remove","id":"one","expected":"4"});
        for operation in [
            json!({"op":"page","sharing":null,"after":null}),
            json!({"op":"preview","sharing":"3","change":remove}),
        ] {
            assert!(matches!(parse(operation), Ok((_, call)) if !asks_elsewhere(&call)));
        }
    }

    #[test]
    fn a_refusal_carries_its_reason_only_if_there_is_one() {
        assert_eq!(protected(None), json!({"status":"protected"}));
        assert_eq!(
            protected(Some(AssistantWatchRefusal::NoRight)),
            json!({"status":"protected","reason":"no_right"})
        );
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
        for unknown in [
            "label",
            "last_verified_at",
            "gap",
            "last_event_at",
            "expires_at",
        ] {
            assert!(shown[unknown].is_null());
        }
        assert!(!shown.to_string().contains("private-handle"));
        Ok(())
    }

    fn on() -> Value {
        json!({
            "kind":"on",
            "limits":{"per_day":4,"quiet_from_minute":1320,"quiet_until_minute":480},
        })
    }

    #[test]
    fn a_switch_is_read_strictly_and_never_asked_for_by_the_page() {
        let preview = |change: Value| {
            parse(json!({
                "op":"preview", "sharing":"3", "change":{"kind":"decisions","change":change},
            }))
        };
        assert!(matches!(
            preview(on()),
            Ok((Some(_), Call::Decisions {
                action: Decide::Preview { change: Switch::On { limits } },
            })) if limits.valid() && limits.per_day == 4
        ));
        assert!(matches!(
            preview(json!({"kind":"off"})),
            Ok((
                _,
                Call::Decisions {
                    action: Decide::Preview {
                        change: Switch::Off {}
                    },
                }
            ))
        ));
        let mut unknown = on();
        unknown["always"] = json!(true);
        for invalid in [
            json!({"kind":"on"}),
            json!({"kind":"on","limits":{"per_day":4}}),
            json!({"kind":"off","limits":on()["limits"]}),
            json!({"kind":"status"}),
            unknown,
            Value::Null,
        ] {
            assert!(matches!(preview(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn a_confirmed_switch_repeats_the_review_and_needs_no_device_code() {
        let until = "2026-05-01T10:01:00.123456789Z";
        for shown in [on(), json!({"kind":"off"})] {
            let Ok((_, call)) = parse(json!({
                "op":"preview", "sharing":"3", "change":{"kind":"decisions","change":shown},
            })) else {
                panic!("a switch must be previewed");
            };
            assert!(!call.writes());
            let Call::Decisions {
                action: Decide::Preview { change },
            } = call
            else {
                panic!("a switch must be previewed");
            };
            let operation = json!({
                "op":"apply", "sharing":"3", "change":show_switch(&change),
                "review":"ab".repeat(32), "review_until":until,
            });
            assert!(!(SLOT.needs_device)(&operation));
            let Ok((Some(_), call)) = parse(operation) else {
                panic!("a review must be confirmed");
            };
            assert!(call.writes());
            let Ok(end) = until.parse::<Timestamp>() else {
                panic!("the end is a time");
            };
            assert!(lapsed(&call, end) && !lapsed(&call, Timestamp::UNIX_EPOCH));
            assert!(matches!(
                call,
                Call::Decisions {
                    action: Decide::Apply { change: sent, review_until, .. },
                } if sent == change && review_until == end
            ));
        }
        let status = Call::Decisions {
            action: Decide::Status {},
        };
        assert!(!status.writes() && !lapsed(&status, Timestamp::MAX));
    }

    #[test]
    fn an_unknown_use_is_null_and_a_switch_of_null_is_off()
    -> std::result::Result<(), serde_json::Error> {
        let show = |used: Option<u8>| -> std::result::Result<Value, serde_json::Error> {
            let mut switch = json!({
                "limits":on()["limits"], "time_zone":"Europe/Berlin", "since":EXACT,
            });
            if let Some(used) = used {
                switch["used_today"] = json!(used);
            }
            let status = serde_json::from_value(json!({
                "switch":switch, "recent":[{"watch":"private-watch","at":EXACT,"outcome":"asking"}],
            }))?;
            Ok(show_decisions(&status))
        };
        let unknown = show(None)?;
        assert!(unknown["switch"]["used_today"].is_null());
        assert!(unknown["switch"]["waits_for"].is_null());
        assert_eq!(show(Some(0))?["switch"]["used_today"], 0);
        for absent in ["kind", "reason", "missing"] {
            assert!(unknown["recent"][0][absent].is_null());
        }
        assert_eq!(unknown["recent"][0]["at"], EXACT);
        assert!(!unknown.to_string().contains("private-watch"));
        let off = show_decisions(&serde_json::from_value(json!({"recent":[]}))?);
        assert!(off["switch"].is_null());
        Ok(())
    }
}
