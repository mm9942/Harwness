//! When and how the assistant may reach out. Less contact applies at once.
//! More contact needs a preview of the host and a fresh code from the enrolled
//! device. A change without an answer stays uncertain and is never repeated.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harwness_sdk::{
    AssistantContactAction as Call, AssistantContactChange as Change, AssistantContactMode as Mode,
    AssistantContactReply, AssistantContactResult as Outcome,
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
}

/// The settings that a device can change here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Mode { mode: Mode },
    Research { enabled: bool },
    Interval { hours: u16 },
}

impl Wish {
    fn change(self) -> Change {
        match self {
            Self::Mode { mode } => Change::SetMode { mode },
            Self::Research { enabled } => Change::SetResearch { enabled },
            Self::Interval { hours } => Change::SetInterval { hours },
        }
    }

    /// Shown on the enrolled device next to the checksum.
    fn summary(self) -> String {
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

impl Operation {
    fn step(self) -> Result<Step> {
        Ok(match self {
            Self::Inspect { sharing, after } => Step {
                sharing: sharing.as_deref().map(revision).transpose()?,
                call: Call::Inspect { after },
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
                    change: change.change(),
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
                call: Call::Preview {
                    expected: number(&expected)?,
                    change: change.change(),
                },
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
                    call: Call::Apply {
                        expected,
                        change: change.change(),
                        review: review.clone(),
                        review_until: until,
                    },
                    wish: Some(change),
                    confirmed: Some(Confirmed {
                        expected,
                        wish: change,
                        review,
                        review_until: until,
                        handle,
                    }),
                }
            }
        })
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
    let step = serde_json::from_value::<Operation>(operation)
        .map_err(|_| Failure::Invalid)?
        .step()?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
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
    let writes = step.call.writes();
    let continues = step.sharing.is_some();
    let start = Instant::now();
    let reply = session
        .client
        .contact_if_current(&session.selection, grant, step.sharing, step.call, || {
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
            // A withdrawn grant still ends the view here.
            if matches!(reason, Failure::Denied | Failure::Unsupported) {
                session.refresh_permissions().await?;
            }
            return failed(writes, continues, reason).map(|status| json!({"status":status}));
        }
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
        Outcome::Applied { withdrawn, .. } => {
            Ok(json!({"status":"applied", "withdrawn":withdrawn}))
        }
        Outcome::Unchanged => Ok(json!({"status":"unchanged"})),
        Outcome::Conflict => Ok(json!({"status":"conflict"})),
        Outcome::Protected => Ok(json!({"status":"protected"})),
        // No operation here asks for the reason of a message.
        Outcome::Reason { .. } => Err(Failure::Changed),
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
        confirmed.wish,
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

    fn parse(value: Value) -> Result<Step> {
        serde_json::from_value::<Operation>(value)
            .map_err(|_| Failure::Invalid)?
            .step()
    }

    #[test]
    fn only_the_three_settings_and_exact_revisions_are_accepted() {
        assert!(matches!(
            parse(json!({"op":"inspect","sharing":null,"after":null})),
            Ok(Step { sharing: None, call: Call::Inspect { after: None }, .. })
        ));
        assert!(matches!(
            parse(json!({"op":"reduce","sharing":"3","expected":"0","change":{"kind":"mode","mode":"off"}})),
            Ok(Step {
                sharing: Some(_),
                call: Call::Reduce { expected: 0, change: Change::SetMode { mode: Mode::Off } },
                confirmed: None,
                ..
            })
        ));
        assert!(matches!(
            parse(json!({"op":"preview","sharing":"3","expected":"4","change":{"kind":"research","enabled":true}})),
            Ok(Step {
                call: Call::Preview { expected: 4, change: Change::SetResearch { enabled: true } },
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
        assert!(matches!(failed(false, true, Failure::Denied), Ok("conflict")));
        for reason in [Failure::Denied, Failure::Unsupported, Failure::Invalid] {
            assert!(matches!(failed(false, false, reason), Ok("unavailable")));
        }
        assert!(matches!(
            failed(false, true, Failure::Offline),
            Err(Failure::Offline)
        ));
    }
}
