//! When and how the assistant may reach out. Less contact applies at once.
//! More contact needs a preview of the host and a fresh code from the enrolled
//! device. A change without an answer stays uncertain and is never repeated.
//! A message that the assistant started can be explained, muted or answered
//! with a wish for less contact.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harw_types::ItemId;
use harwness_sdk::{
    AssistantContactAction as Call, AssistantContactChange as Change,
    AssistantContactLookBackSetting as LookBackSetting, AssistantContactMode as Mode,
    AssistantContactReply, AssistantContactResult as Outcome, AssistantContactSource as Source,
    AssistantContactTarget as Target, AssistantContactTopicsChange as TopicsChange,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |operation| operation["op"] == "apply",
    run,
};

const LEASE: Duration = Duration::from_secs(90);

/// `sharing` and `expected` are the exact values of the answer before.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Inspect {
        sharing: Option<String>,
        after: Option<String>,
    },
    /// Topics of this device and the daily look back.
    Topics {
        sharing: String,
        after: Option<String>,
    },
    Reduce {
        sharing: String,
        expected: String,
        change: Wish,
    },
    Preview {
        sharing: String,
        expected: String,
        change: Wish,
    },
    Apply {
        sharing: String,
        expected: String,
        change: Wish,
        review: String,
        review_until: String,
        handle: String,
    },
    /// Both start at one message and read the rules first.
    Why {
        message: String,
    },
    Feedback {
        message: String,
        wish: Feedback,
    },
}

/// Can only reduce contact, so it applies at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Feedback {
    Mute,
    LessOften,
}

/// The settings, topics and look back that a device can change here.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Mode {
        mode: Mode,
    },
    Research {
        enabled: bool,
    },
    Interval {
        hours: u16,
    },
    Unmute {
        topic: String,
    },
    AllowTopic {
        topic: String,
    },
    WithdrawTopic {
        topic: String,
    },
    LookBackOn {
        from_minute: u16,
        time_zone: String,
        with_topics: bool,
    },
    LookBackOff {},
}

impl Wish {
    /// None for a change of the topics or of the look back.
    fn change(&self) -> Option<Change> {
        Some(match self {
            Self::Mode { mode } => Change::SetMode { mode: *mode },
            Self::Research { enabled } => Change::SetResearch { enabled: *enabled },
            Self::Interval { hours } => Change::SetInterval { hours: *hours },
            Self::Unmute { topic } => Change::Unmute {
                topic: topic.clone(),
            },
            _ => return None,
        })
    }

    fn topics(&self) -> Option<TopicsChange> {
        Some(match self {
            Self::AllowTopic { topic } => TopicsChange::Allow {
                topic: topic.clone(),
            },
            Self::WithdrawTopic { topic } => TopicsChange::Withdraw {
                topic: topic.clone(),
            },
            Self::LookBackOn {
                from_minute,
                time_zone,
                with_topics,
            } => TopicsChange::SetLookBack {
                setting: Some(LookBackSetting {
                    from_minute: *from_minute,
                    time_zone: time_zone.clone(),
                    with_topics: *with_topics,
                }),
            },
            Self::LookBackOff {} => TopicsChange::SetLookBack { setting: None },
            _ => return None,
        })
    }

    fn preview(&self, expected: u64) -> Result<Call> {
        match (self.change(), self.topics()) {
            (Some(change), None) => Ok(Call::Preview { expected, change }),
            (None, Some(change)) => Ok(Call::PreviewTopics { expected, change }),
            _ => Err(Failure::Invalid),
        }
    }

    fn apply(&self, expected: u64, review: String, review_until: Timestamp) -> Result<Call> {
        match (self.change(), self.topics()) {
            (Some(change), None) => Ok(Call::Apply {
                expected,
                change,
                review,
                review_until,
            }),
            (None, Some(change)) => Ok(Call::ApplyTopics {
                expected,
                change,
                review,
                review_until,
            }),
            _ => Err(Failure::Invalid),
        }
    }

    /// Shown on the enrolled device next to the checksum.
    fn summary(&self) -> String {
        match self {
            Self::Mode { mode: Mode::Off } => "Kontakt nur auf Anfrage".into(),
            Self::Mode {
                mode: Mode::FollowUps,
            } => "Kontakt: freigegebene Nachfragen erlauben".into(),
            Self::Mode {
                mode: Mode::Personal,
            } => "Kontakt: eigene Initiative des Assistenten erlauben".into(),
            Self::Research { enabled: true } => "Recherche ohne Anfrage erlauben".into(),
            Self::Research { enabled: false } => "Recherche ohne Anfrage ausschalten".into(),
            Self::Interval { hours } => format!("Kontakt: Mindestabstand {hours} Stunden"),
            Self::Unmute { .. } => "Kontakt: stummgeschaltetes Thema wieder erlauben".into(),
            Self::AllowTopic { .. } => {
                "Kontakt: Thema für eigene Nachrichten des Assistenten erlauben".into()
            }
            Self::WithdrawTopic { .. } => "Kontakt: Erlaubnis für ein Thema zurückziehen".into(),
            Self::LookBackOn {
                from_minute,
                time_zone,
                with_topics,
            } => format!(
                "Täglichen Rückblick ab {:02}:{:02} ({}) einschalten{}",
                from_minute / 60,
                from_minute % 60,
                time_zone.escape_default(),
                if *with_topics {
                    ", auch mit erlaubten Themen"
                } else {
                    ""
                }
            ),
            Self::LookBackOff {} => "Täglichen Rückblick ausschalten".into(),
        }
    }
}

/// The confirmation that `apply` names again.
struct Confirmed {
    expected: u64,
    wish: Wish,
    review: String,
    review_until: Timestamp,
    handle: String,
}

/// One checked request. `confirmed` is set for `apply` only.
struct Step {
    sharing: Option<NonZeroU64>,
    call: Call,
    wish: Option<Wish>,
    confirmed: Option<Confirmed>,
}

enum Plan {
    Step(Step),
    /// No wish asks only for the reason.
    Message {
        item: ItemId,
        wish: Option<Feedback>,
    },
}

/// Only a message that the assistant started.
fn opening(id: String) -> Result<ItemId> {
    ItemId::try_from_str(id)
        .ok()
        .filter(harw_protocol::uia::is_personal_interaction_item_id)
        .ok_or(Failure::Invalid)
}

impl Operation {
    fn plan(self) -> Result<Plan> {
        Ok(Plan::Step(match self {
            Self::Why { message } => {
                return Ok(Plan::Message {
                    item: opening(message)?,
                    wish: None,
                });
            }
            Self::Feedback { message, wish } => {
                return Ok(Plan::Message {
                    item: opening(message)?,
                    wish: Some(wish),
                });
            }
            // More contact always needs its preview.
            Self::Reduce {
                change: Wish::Unmute { .. },
                ..
            } => return Err(Failure::Invalid),
            Self::Inspect { sharing, after } => Step {
                sharing: sharing.as_deref().map(revision).transpose()?,
                call: Call::Inspect { after },
                wish: None,
                confirmed: None,
            },
            Self::Topics { sharing, after } => Step {
                sharing: Some(revision(&sharing)?),
                call: Call::Topics { after },
                wish: None,
                confirmed: None,
            },
            Self::Reduce {
                sharing,
                expected,
                change,
            } => Step {
                sharing: Some(revision(&sharing)?),
                call: Call::Reduce {
                    expected: number(&expected)?,
                    change: change.change().ok_or(Failure::Invalid)?,
                },
                wish: Some(change),
                confirmed: None,
            },
            Self::Preview {
                sharing,
                expected,
                change,
            } => Step {
                sharing: Some(revision(&sharing)?),
                call: change.preview(number(&expected)?)?,
                wish: Some(change),
                confirmed: None,
            },
            Self::Apply {
                sharing,
                expected,
                change,
                review,
                review_until,
                handle,
            } => {
                let expected = number(&expected)?;
                let until = review_until
                    .parse::<Timestamp>()
                    .ok()
                    .filter(|until| until.to_string() == review_until)
                    .ok_or(Failure::Invalid)?;
                Step {
                    sharing: Some(revision(&sharing)?),
                    call: change.apply(expected, review.clone(), until)?,
                    wish: Some(change.clone()),
                    confirmed: Some(Confirmed {
                        expected,
                        wish: change,
                        review,
                        review_until: until,
                        handle,
                    }),
                }
            }
        }))
    }
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before. A policy starts at zero.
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
    access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(visit(session, home, access, operation))
}

async fn visit(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    operation: Value,
) -> Result<Value> {
    let plan = serde_json::from_value::<Operation>(operation)
        .map_err(|_| Failure::Invalid)?
        .plan()?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    let step = match plan {
        Plan::Step(step) => step,
        Plan::Message { item, wish } => return about(session, home, grant, item, wish).await,
    };
    if let Some(confirmed) = &step.confirmed {
        let sharing = step.sharing.ok_or(Failure::Invalid)?;
        if proof(session, grant, sharing, confirmed)? != confirmed.handle {
            return Err(Failure::Review);
        }
        session
            .binding
            .authorize(
                home,
                &confirmed.handle,
                access.code.as_deref().ok_or(Failure::Review)?,
            )
            .map_err(|()| Failure::Review)?;
    }
    let (reply, start) = match exchange(session, home, grant, step.sharing, step.call).await? {
        Ok(answer) => answer,
        Err(status) => return Ok(json!({"status":status})),
    };
    match &reply.result {
        Outcome::View { view } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({
                "status":"rules", "valid_ms":left.as_millis(), "writable":reply.writable,
                "sharing":reply.sharing_revision.to_string(),
                "expected":reply.policy_revision.to_string(),
                "mode":view.mode, "research":view.research_initiative,
                "interval_hours":view.interval_hours,
                // Null means no limit was reported and never becomes zero.
                "daily_limit":view.daily_limit, "weekly_limit":view.weekly_limit,
                "quiet":view.quiet, "paused_until":view.paused_until.map(|time| time.to_string()),
                "topics":view.topics.len(),
                "muted":view.topics.iter().filter(|topic| topic.muted).count(),
                // The host withholds the names here.
                "unmutable":view.topics.iter().filter(|topic| topic.can_unmute)
                    .map(|topic| &topic.id).collect::<Vec<_>>(),
                "next":view.next,
            }))
        }
        Outcome::Review {
            review,
            review_until,
            ..
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let mut confirmed = Confirmed {
                expected: reply.policy_revision,
                wish: step.wish.ok_or(Failure::Changed)?,
                review: review.clone(),
                review_until: *review_until,
                handle: String::new(),
            };
            confirmed.handle = proof(session, grant, reply.sharing_revision, &confirmed)?;
            offer(session, home, &confirmed)?;
            Ok(json!({
                "status":"review", "valid_ms":left.as_millis(),
                "sharing":reply.sharing_revision.to_string(),
                "expected":confirmed.expected.to_string(), "change":confirmed.wish,
                "review":confirmed.review, "review_until":confirmed.review_until.to_string(),
                "handle":confirmed.handle,
            }))
        }
        Outcome::Topics { topics } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({
                "status":"topics", "valid_ms":left.as_millis(), "writable":reply.writable,
                "sharing":reply.sharing_revision.to_string(),
                "expected":reply.policy_revision.to_string(),
                // A missing label means that the source is gone. An unknown
                // look back is not off.
                "offers":topics.offers, "look_back":topics.look_back, "next":topics.next,
            }))
        }
        result => settled(result),
    }
}

/// One request to the host. A status stands for an answer that is missing.
async fn exchange(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Call,
) -> Result<std::result::Result<(AssistantContactReply, Instant), &'static str>> {
    let writes = call.writes();
    let topics = matches!(call, Call::Topics { .. } | Call::PreviewTopics { .. });
    let start = Instant::now();
    let reply = session
        .client
        .contact_if_current(&session.selection, grant, sharing, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await;
    match reply {
        Ok(reply) => Ok(Ok((reply, start))),
        Err(error) => {
            let reason = Failure::from(error);
            // A withdrawn grant still ends the view here.
            if matches!(reason, Failure::Denied | Failure::Unsupported) {
                session.refresh_permissions().await?;
            }
            refused(topics, writes, sharing.is_some(), reason).map(Err)
        }
    }
}

/// The answer to a change, and to anything the host refused.
fn settled(result: &Outcome) -> Result<Value> {
    match result {
        Outcome::Applied { withdrawn, .. } => {
            Ok(json!({"status":"applied", "withdrawn":withdrawn}))
        }
        Outcome::Unchanged => Ok(json!({"status":"unchanged"})),
        Outcome::Conflict => Ok(json!({"status":"conflict"})),
        Outcome::Protected => Ok(json!({"status":"protected"})),
        Outcome::View { .. }
        | Outcome::Review { .. }
        | Outcome::Reason { .. }
        | Outcome::Topics { .. } => Err(Failure::Changed),
    }
}

/// Read the rules, then send exactly one action for this message. Every
/// answer names the message, because the page keeps one answer for all.
async fn about(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    item: ItemId,
    wish: Option<Feedback>,
) -> Result<Value> {
    let named = |mut answer: Value| {
        answer["message"] = json!(item);
        answer
    };
    let inspect = Call::Inspect { after: None };
    let rules = match exchange(session, home, grant, None, inspect).await? {
        Ok((rules, _)) => rules,
        Err(status) => return Ok(named(json!({"status":status}))),
    };
    let expected = rules.policy_revision;
    let call = match wish {
        None => Call::Why {
            message: item.clone(),
        },
        Some(_) if !rules.writable => return Ok(named(json!({"status":"protected"}))),
        Some(Feedback::Mute) => Call::Reduce {
            expected,
            change: Change::Mute {
                target: Target::Message { item: item.clone() },
            },
        },
        Some(Feedback::LessOften) => Call::Reduce {
            expected,
            change: Change::LessOften,
        },
    };
    let sharing = Some(rules.sharing_revision);
    let (reply, start) = match exchange(session, home, grant, sharing, call).await? {
        Ok(answer) => answer,
        Err(status) => return Ok(named(json!({"status":status}))),
    };
    let Outcome::Reason { reason } = &reply.result else {
        return settled(&reply.result).map(named);
    };
    let left = lease(session, &reply, reply.expires_at, start)?;
    Ok(named(json!({
        "status":"reason", "valid_ms":left.as_millis(), "writable":reply.writable,
        "sharing":reply.sharing_revision.to_string(),
        "expected":reply.policy_revision.to_string(),
        "contact":reason.contact, "rule":reason.rule, "source":source(&reason.source),
        "topic":reason.topic.as_ref().map(|topic| json!({
            "id":topic.id, "label":topic.label, "muted":topic.muted,
            "can_unmute":topic.can_unmute,
        })),
        "sent_at":reason.sent_at.to_string(),
    })))
}

/// A revision is text, because JavaScript would round it.
fn source(source: &Source) -> Value {
    match source {
        Source::Unavailable => json!({"kind":"unavailable"}),
        Source::Memory { label, revision } => {
            json!({"kind":"memory", "label":label, "revision":revision.to_string()})
        }
        Source::Conversation { recorded_at } => {
            json!({"kind":"conversation", "recorded_at":recorded_at.to_string()})
        }
        Source::Web {
            name,
            url,
            observed_at,
        } => {
            json!({"kind":"web", "name":name, "url":url, "observed_at":observed_at.to_string()})
        }
    }
}

/// The time that remains for one answer.
fn lease(
    session: &Session,
    reply: &AssistantContactReply,
    expires: Timestamp,
    start: Instant,
) -> Result<Duration> {
    let until = grant_deadline(start, reply.checked_at, expires)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(left)
}

/// Binds the confirmation to this login, selection, grant, release, policy
/// and the exact host preview.
fn proof(
    session: &Session,
    grant: NonZeroU64,
    sharing: NonZeroU64,
    confirmed: &Confirmed,
) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/contact/v1",
        &session.binding,
        &session.selected,
        grant,
        sharing,
        confirmed.expected,
        &confirmed.wish,
        &confirmed.review,
        confirmed.review_until,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string())
}

/// Show the change on the enrolled device, which gives the code for it.
fn offer(session: &Session, home: &Path, confirmed: &Confirmed) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: confirmed.handle.clone(),
                summary: format!(
                    "UIA {} · {} · Prüfsumme {}",
                    label.instance.key.instance_id.as_str(),
                    confirmed.wish.summary(),
                    confirmed.handle
                ),
            }],
        )
        .map_err(|()| Failure::Review)
}

/// An older host refuses the topics. Only reading or previewing them says so;
/// every other failure is judged by [`failed`].
fn refused(topics: bool, writes: bool, continues: bool, reason: Failure) -> Result<&'static str> {
    match reason {
        Failure::Unsupported if topics && !writes => Ok("topics_unsupported"),
        reason => failed(writes, continues, reason),
    }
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

    fn planned(value: Value) -> Result<Plan> {
        serde_json::from_value::<Operation>(value)
            .map_err(|_| Failure::Invalid)?
            .plan()
    }

    fn parse(value: Value) -> Result<Step> {
        match planned(value)? {
            Plan::Step(step) => Ok(step),
            Plan::Message { .. } => Err(Failure::Changed),
        }
    }

    #[test]
    fn a_message_operation_names_only_a_message_of_the_assistant() {
        let id = format!("uia-opening-v1-{}", "ab".repeat(32));
        assert!(matches!(
            planned(json!({"op":"why","message":id})),
            Ok(Plan::Message { item, wish: None }) if item.as_str() == id
        ));
        for (name, wish) in [
            ("mute", Feedback::Mute),
            ("less_often", Feedback::LessOften),
        ] {
            assert!(matches!(
                planned(json!({"op":"feedback","message":id,"wish":name})),
                Ok(Plan::Message { item, wish: Some(found) })
                    if item.as_str() == id && found == wish
            ));
        }
        for invalid in [
            json!({"op":"why","message":"assistant-1"}),
            json!({"op":"why","message":""}),
            json!({"op":"why","message":id,"sharing":"3"}),
            json!({"op":"feedback","message":id}),
            json!({"op":"feedback","message":id,"wish":"unmute"}),
            json!({"op":"feedback","message":"assistant-1","wish":"mute"}),
        ] {
            assert!(matches!(planned(invalid), Err(Failure::Invalid)));
        }
        for op in ["why", "feedback"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
        }
    }

    #[test]
    fn an_unmute_is_only_previewed() {
        let change = json!({"kind":"unmute","topic":"cd".repeat(32)});
        let send = |op: &str| parse(json!({"op":op,"sharing":"3","expected":"4","change":change}));
        assert!(matches!(
            send("preview"),
            Ok(Step {
                call: Call::Preview { expected: 4, change: Change::Unmute { .. } },
                wish: Some(Wish::Unmute { topic }),
                ..
            }) if topic == "cd".repeat(32)
        ));
        assert!(matches!(send("reduce"), Err(Failure::Invalid)));
    }

    #[test]
    fn an_answer_keeps_every_digit_and_hides_an_unavailable_source() {
        let memory = Source::Memory {
            label: "Garden".into(),
            revision: u64::MAX,
        };
        assert_eq!(source(&memory)["revision"], json!(u64::MAX.to_string()));
        assert_eq!(source(&Source::Unavailable), json!({"kind":"unavailable"}));
        assert!(matches!(
            settled(&Outcome::Applied { revision: 5, withdrawn: None }),
            Ok(answer) if answer["withdrawn"].is_null()
        ));
    }

    #[test]
    fn only_the_known_settings_and_exact_revisions_are_accepted() {
        assert!(matches!(
            parse(json!({"op":"inspect","sharing":null,"after":null})),
            Ok(Step {
                sharing: None,
                call: Call::Inspect { after: None },
                ..
            })
        ));
        assert!(matches!(
            parse(
                json!({"op":"reduce","sharing":"3","expected":"0","change":{"kind":"mode","mode":"off"}})
            ),
            Ok(Step {
                sharing: Some(_),
                call: Call::Reduce {
                    expected: 0,
                    change: Change::SetMode { mode: Mode::Off }
                },
                confirmed: None,
                ..
            })
        ));
        assert!(matches!(
            parse(
                json!({"op":"preview","sharing":"3","expected":"4","change":{"kind":"research","enabled":true}})
            ),
            Ok(Step {
                call: Call::Preview {
                    expected: 4,
                    change: Change::SetResearch { enabled: true }
                },
                wish: Some(Wish::Research { enabled: true }),
                ..
            })
        ));
        for invalid in [
            json!({"op":"inspect","sharing":"0","after":null}),
            json!({"op":"reduce","sharing":3,"expected":"0","change":{"kind":"mode","mode":"off"}}),
            json!({"op":"reduce","sharing":"3","expected":"00","change":{"kind":"mode","mode":"off"}}),
            json!({"op":"reduce","sharing":"3","expected":"+1","change":{"kind":"mode","mode":"off"}}),
            json!({"op":"reduce","sharing":"3","expected":u64::MAX.to_string(),"change":{"kind":"mode","mode":"off"}}),
            json!({"op":"reduce","sharing":"3","expected":"1","change":{"kind":"mode","mode":"always"}}),
            json!({"op":"reduce","sharing":"3","expected":"1","change":{"kind":"less_often"}}),
            json!({"op":"preview","expected":"1","change":{"kind":"interval","hours":48}}),
            json!({"op":"allow","sharing":"3","topic":"x"}),
            Value::Null,
        ] {
            assert!(matches!(parse(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn an_apply_repeats_the_exact_review_and_needs_the_enrolled_device() {
        let apply = |until: &str| {
            json!({
                "op":"apply", "sharing":"3", "expected":"4",
                "change":{"kind":"mode","mode":"personal"}, "review":"ab".repeat(32),
                "review_until":until, "handle":"cd".repeat(32),
            })
        };
        let exact = "2026-05-01T10:00:00.123456789Z";
        let step = parse(apply(exact));
        assert!(matches!(
            &step,
            Ok(Step { call: Call::Apply { review_until, .. }, confirmed: Some(confirmed), .. })
                if review_until.to_string() == exact && confirmed.review_until == *review_until
        ));
        for wrong in ["2026-05-01T12:00:00+02:00", "soon", ""] {
            assert!(matches!(parse(apply(wrong)), Err(Failure::Invalid)));
        }
        assert!((SLOT.needs_device)(&apply(exact)));
        for op in ["inspect", "reduce", "preview"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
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
    fn the_topics_are_read_and_every_change_of_them_is_previewed() {
        assert!(matches!(
            parse(json!({"op":"topics","sharing":"3","after":null})),
            Ok(Step {
                sharing: Some(_),
                call: Call::Topics { after: None },
                wish: None,
                confirmed: None,
            })
        ));
        for invalid in [
            json!({"op":"topics","after":null}),
            json!({"op":"topics","sharing":"0","after":null}),
        ] {
            assert!(matches!(parse(invalid), Err(Failure::Invalid)));
        }
        let topic = "cd".repeat(32);
        for change in [
            json!({"kind":"allow_topic","topic":topic}),
            json!({"kind":"withdraw_topic","topic":topic}),
            json!({"kind":"look_back_on","from_minute":240,"time_zone":"Europe/Berlin",
                "with_topics":false}),
            json!({"kind":"look_back_off"}),
        ] {
            let send =
                |op: &str| parse(json!({"op":op,"sharing":"3","expected":"4","change":change}));
            assert!(matches!(
                send("preview"),
                Ok(Step {
                    call: Call::PreviewTopics { expected: 4, .. },
                    wish: Some(_),
                    confirmed: None,
                    ..
                })
            ));
            assert!(matches!(send("reduce"), Err(Failure::Invalid)));
            let apply = json!({
                "op":"apply", "sharing":"3", "expected":"4", "change":change,
                "review":"ab".repeat(32), "review_until":"2026-05-01T10:00:00Z",
                "handle":"cd".repeat(32),
            });
            assert!((SLOT.needs_device)(&apply));
            assert!(matches!(
                parse(apply),
                Ok(Step {
                    call: Call::ApplyTopics { expected: 4, .. },
                    confirmed: Some(_),
                    ..
                })
            ));
        }
    }

    #[test]
    fn only_a_read_of_the_topics_names_an_older_host() {
        assert!(matches!(
            refused(true, false, true, Failure::Unsupported),
            Ok("topics_unsupported")
        ));
        assert!(matches!(
            refused(false, false, true, Failure::Unsupported),
            Ok("unavailable")
        ));
        assert!(matches!(
            refused(true, false, true, Failure::Denied),
            Ok("conflict")
        ));
        assert!(matches!(
            refused(false, true, true, Failure::Unsupported),
            Ok("uncertain")
        ));
    }
}
