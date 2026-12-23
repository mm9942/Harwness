//! What the background work of the assistant waits for. The list stays
//! readable without the answer right, which only the list itself reports. An
//! answer needs a fresh code from the enrolled device. It is sent once, and
//! afterwards only its state is read. The bridge keeps nothing between two
//! calls: the confirmation is rebuilt from the exact request. These are not
//! the approvals of an ordinary session.

use std::{
    num::NonZeroU64,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    ASSISTANT_APPROVALS_PAGE, AssistantApprovalDecision as Decision, AssistantApprovalRow,
    AssistantApprovalState as State, AssistantApprovalsAction as Call, AssistantApprovalsReply,
    AssistantApprovalsRequest, AssistantApprovalsResult as Outcome,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |operation| operation["op"] == "answer",
    run,
};

const LEASE: Duration = Duration::from_secs(90);

/// Every ID is the exact value of a row on the page.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Page {
        after: Option<String>,
    },
    Inspect {
        approval_id: String,
    },
    /// Checks that the question is still open and offers the code. It decides
    /// nothing.
    Review {
        approval_id: String,
        decision: Decision,
        note: Option<String>,
    },
    Answer {
        approval_id: String,
        decision: Decision,
        note: Option<String>,
        handle: String,
    },
}

/// The host reports the answer right only with the list, so this is no more
/// than the right to read it.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [Capability::ReadConversation, Capability::ObserveActivity]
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
    let operation = serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    // An open message must be settled before an answer.
    if matches!(
        operation,
        Operation::Review { .. } | Operation::Answer { .. }
    ) && session.chat.pending()
    {
        return Err(Failure::Unknown);
    }
    match operation {
        Operation::Page { after } => {
            let call = Call::Page {
                after,
                limit: ASSISTANT_APPROVALS_PAGE,
            };
            let Some((reply, left)) = read(session, home, grant, call).await? else {
                return Ok(status("unavailable"));
            };
            let Outcome::Page {
                rows,
                next,
                pending,
            } = &reply.result
            else {
                return Err(Failure::Changed);
            };
            Ok(json!({
                "status":"approvals", "valid_ms":left, "can_answer":reply.can_answer,
                "rows":rows.iter().map(|row| show(row, reply.checked_at)).collect::<Vec<_>>(),
                // Null means that the host could not count them.
                "next":next, "pending":pending,
            }))
        }
        Operation::Inspect { approval_id } => {
            let call = Call::Inspect { approval_id };
            let Some((reply, _)) = read(session, home, grant, call).await? else {
                return Ok(status("unavailable"));
            };
            state(&reply.result).map(|(_, shown)| shown)
        }
        Operation::Review {
            approval_id,
            decision,
            note,
        } => {
            // Refuses a wrong note before the device is asked for a code.
            check(session, grant, answer(&approval_id, decision, note.clone()))?;
            let call = Call::Inspect {
                approval_id: approval_id.clone(),
            };
            let Some((reply, left)) = read(session, home, grant, call).await? else {
                return Ok(status("unavailable"));
            };
            let (now, shown) = state(&reply.result)?;
            if now != State::Pending {
                return Ok(shown);
            }
            if !reply.can_answer {
                return Ok(status("read_only"));
            }
            let note = note.as_deref();
            let handle = proof(
                &session.binding,
                &session.selected,
                grant,
                &approval_id,
                decision,
                note,
            )?;
            offer(session, home, decision, &handle)?;
            Ok(json!({
                "status":"review", "valid_ms":left, "approval_id":approval_id,
                "decision":decision, "note":note, "handle":handle,
            }))
        }
        Operation::Answer {
            approval_id,
            decision,
            note,
            handle,
        } => {
            let call = answer(&approval_id, decision, note.clone());
            check(session, grant, call.clone())?;
            let expected = proof(
                &session.binding,
                &session.selected,
                grant,
                &approval_id,
                decision,
                note.as_deref(),
            )?;
            if expected != handle {
                return Err(Failure::Review);
            }
            session
                .binding
                .authorize(
                    home,
                    &handle,
                    access.code.as_deref().ok_or(Failure::Review)?,
                )
                .map_err(|()| Failure::Review)?;
            let (sent, start, reply) = dispatch(session, home, grant, call).await;
            let reply = match reply {
                // A late reply proves nothing.
                Ok(reply) => lease(session, &reply, start).map(|_| reply.result),
                Err(reason) => Err(reason),
            };
            if !sent
                && matches!(reply, Err(Failure::Denied | Failure::Unsupported))
                && let Err(lost) = session.refresh_permissions().await
                && matches!(lost, Failure::Denied | Failure::Changed)
            {
                // Only a withdrawn grant ends the login.
                return Err(lost);
            }
            Ok(settled(sent, &approval_id, reply))
        }
    }
}

fn answer(approval_id: &str, decision: Decision, note: Option<String>) -> Call {
    Call::Answer {
        approval_id: approval_id.to_owned(),
        decision,
        note,
    }
}

/// The same check that the client library and the host make.
fn check(session: &Session, grant: NonZeroU64, action: Call) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    AssistantApprovalsRequest {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        action,
    }
    .validate()
    .map_err(|_| Failure::Invalid)
}

/// One read with the time it may be shown. None if the host does not offer it.
async fn read(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    call: Call,
) -> Result<Option<(AssistantApprovalsReply, u128)>> {
    check(session, grant, call.clone())?;
    let (_, start, reply) = dispatch(session, home, grant, call).await;
    match reply {
        Ok(reply) => {
            let left = lease(session, &reply, start)?;
            Ok(Some((reply, left)))
        }
        Err(Failure::Denied | Failure::Unsupported) => {
            // A withdrawn grant still ends the view here.
            session.refresh_permissions().await?;
            Ok(None)
        }
        // The request was checked above, so the local state has changed.
        Err(Failure::Invalid) => Err(Failure::Page),
        Err(reason) => Err(reason),
    }
}

/// One request, and whether it has left this process.
async fn dispatch(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    call: Call,
) -> (bool, Instant, Result<AssistantApprovalsReply>) {
    let sent = AtomicBool::new(false);
    let start = Instant::now();
    // The check runs immediately before the only request.
    let reply = session
        .client
        .approvals_if_current(&session.selection, grant, call, || {
            let current = session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now());
            sent.store(current, Ordering::Relaxed);
            current
        })
        .await
        .map_err(Failure::from);
    (sent.load(Ordering::Relaxed), start, reply)
}

/// The milliseconds that remain for one reply.
fn lease(session: &Session, reply: &AssistantApprovalsReply, start: Instant) -> Result<u128> {
    // A late reply closes this page only, never the login.
    let until = grant_deadline(start, reply.checked_at, reply.expires_at)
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

fn status(name: &'static str) -> Value {
    json!({"status":name})
}

/// What became of one answer. Once it was sent, only a clear reply of the host
/// says more than unknown.
fn settled(sent: bool, id: &str, reply: Result<Outcome>) -> Value {
    match reply {
        Ok(Outcome::Answered { decision, .. }) => {
            json!({"status":"answered", "approval_id":id, "decision":decision})
        }
        Ok(Outcome::Conflict { .. }) => json!({"status":"conflict", "approval_id":id}),
        Ok(Outcome::Protected) => status("protected"),
        Err(_) if !sent => status("unavailable"),
        _ => json!({"status":"uncertain", "approval_id":id}),
    }
}

fn state(result: &Outcome) -> Result<(State, Value)> {
    let Outcome::State {
        approval_id,
        state,
        decided_at,
    } = result
    else {
        return Err(Failure::Changed);
    };
    let shown = json!({
        "status":"state", "approval_id":approval_id, "state":state,
        "decided_at":decided_at.map(|time| time.to_string()),
    });
    Ok((*state, shown))
}

/// A value the host did not report stays null and is never left out.
fn show(row: &AssistantApprovalRow, checked_at: Timestamp) -> Value {
    json!({
        "approval_id":row.approval_id, "local_only":row.local_only, "kind":row.kind,
        "title":row.title, "question":row.question, "workspace":row.workspace, "scope":row.scope,
        "effect":row.effect, "created_at":row.created_at.to_string(),
        "expires_at":row.expires_at.map(|time| time.to_string()),
        // From the clock of the host, so the page needs none of its own.
        "expires_ms":row.expires_at.map(|time| {
            time.as_millisecond().saturating_sub(checked_at.as_millisecond()).max(0)
        }),
    })
}

/// Binds the confirmation to this login, selection and grant and to the exact
/// answer.
fn proof(
    binding: &impl Serialize,
    selected: &impl Serialize,
    grant: NonZeroU64,
    approval_id: &str,
    decision: Decision,
    note: Option<&str>,
) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/approvals/v1",
        binding,
        selected,
        grant,
        approval_id,
        decision,
        note,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string())
}

/// Show the decision on the enrolled device, which gives the code for it.
fn offer(session: &Session, home: &Path, decision: Decision, handle: &str) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: handle.to_owned(),
                summary: summary(label.instance.key.instance_id.as_str(), decision, handle),
            }],
        )
        .map_err(|()| Failure::Review)
}

/// The device keeps this text, so it never holds the question, its scope, its
/// title or the note. The checksum binds them.
fn summary(instance: &str, decision: Decision, handle: &str) -> String {
    let decision = match decision {
        Decision::Approve => "Freigabe erteilen",
        Decision::Deny => "Freigabe ablehnen und Auftrag beenden",
    };
    format!("UIA {instance} · {decision} · Prüfsumme {handle}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> String {
        format!("job@{}", "cd".repeat(32))
    }

    fn parse(value: Value) -> Result<Operation> {
        serde_json::from_value(value).map_err(|_| Failure::Invalid)
    }

    #[test]
    fn operations_are_strict_and_only_an_answer_needs_the_device() {
        let valid = [
            (json!({"op":"page","after":null}), false),
            (json!({"op":"inspect","approval_id":id()}), false),
            (
                json!({"op":"review","approval_id":id(),"decision":"deny","note":null}),
                false,
            ),
            (
                json!({
                    "op":"answer","approval_id":id(),"decision":"approve","note":"Kurz",
                    "handle":"ab".repeat(32),
                }),
                true,
            ),
        ];
        for (operation, device) in valid {
            assert_eq!((SLOT.needs_device)(&operation), device);
            assert!(parse(operation).is_ok());
        }
        assert!(!(SLOT.needs_device)(&Value::Null));
        for invalid in [
            json!({"op":"page","after":null,"limit":99}),
            json!({"op":"inspect"}),
            json!({"op":"review","approval_id":id(),"decision":"always","note":null}),
            json!({"op":"answer","approval_id":id(),"decision":"approve","note":null}),
            json!({
                "op":"answer","approval_id":id(),"decision":"approve","note":null,
                "handle":"ab".repeat(32),"can_answer":true,
            }),
            Value::Null,
        ] {
            assert!(parse(invalid).is_err());
        }
    }

    #[test]
    fn the_confirmation_covers_the_exact_answer() {
        let one = NonZeroU64::MIN;
        let two = one.saturating_add(1);
        let (first, other) = (id(), format!("other@{}", "cd".repeat(32)));
        let make = |binding: &str, selected: &str, grant, id: &str, decision, note| {
            proof(&binding, &selected, grant, id, decision, note).ok()
        };
        let exact = make("login", "one", one, &first, Decision::Approve, Some("Kurz"));
        assert!(exact.is_some());
        for changed in [
            make("other", "one", one, &first, Decision::Approve, Some("Kurz")),
            make("login", "two", one, &first, Decision::Approve, Some("Kurz")),
            make("login", "one", two, &first, Decision::Approve, Some("Kurz")),
            make("login", "one", one, &other, Decision::Approve, Some("Kurz")),
            make("login", "one", one, &first, Decision::Deny, Some("Kurz")),
            make("login", "one", one, &first, Decision::Approve, Some("Lang")),
            make("login", "one", one, &first, Decision::Approve, None),
        ] {
            assert!(changed.is_some() && changed != exact);
        }
    }

    #[test]
    fn the_device_sees_the_decision_and_its_checksum_only() {
        let handle = "ab".repeat(32);
        let approve = summary("eins", Decision::Approve, &handle);
        assert!(approve.contains("Freigabe erteilen") && approve.contains(&handle));
        assert_ne!(approve, summary("eins", Decision::Deny, &handle));
    }

    #[test]
    fn a_sent_answer_without_a_clear_reply_stays_uncertain() {
        for reason in [Failure::Denied, Failure::Offline, Failure::Page] {
            assert_eq!(settled(true, "a", Err(reason))["status"], "uncertain");
            assert_eq!(settled(false, "a", Err(reason))["status"], "unavailable");
        }
        for (reply, name) in [
            (
                Outcome::Answered {
                    approval_id: id(),
                    decision: Decision::Deny,
                },
                "answered",
            ),
            (Outcome::Conflict { approval_id: id() }, "conflict"),
            (Outcome::Protected, "protected"),
            (Outcome::Unconfirmed { approval_id: id() }, "uncertain"),
        ] {
            assert_eq!(settled(true, "a", Ok(reply))["status"], name);
        }
    }

    #[test]
    fn unknown_values_stay_null() -> std::result::Result<(), serde_json::Error> {
        let row: AssistantApprovalRow = serde_json::from_value(json!({
            "work":"job", "local_only":"launch_unbound", "kind":"question",
            "question":"Weiter?", "created_at":"2026-05-01T10:00:00Z",
        }))?;
        let shown = show(&row, row.created_at);
        for unknown in [
            "approval_id",
            "title",
            "workspace",
            "scope",
            "effect",
            "expires_at",
            "expires_ms",
        ] {
            assert!(shown.get(unknown).is_some_and(Value::is_null), "{unknown}");
        }
        assert_eq!(shown["local_only"], "launch_unbound");
        assert!(shown.get("work").is_none());
        Ok(())
    }
}
