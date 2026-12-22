//! Reminders, results and proposals. The host reports every refusal as a
//! withdrawal, usually because the owner has not released the notices to this
//! device, so a refusal is a status and never ends the login. An acknowledgement
//! without an answer stays uncertain and is never repeated here.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    ASSISTANT_NOTICES_PAGE, AssistantNoticeRow, AssistantNoticesAction, AssistantNoticesResult,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |_| false,
    run,
};

const LEASE: Duration = Duration::from_secs(90);

/// `review` is the sharing revision of the first page. It binds each further
/// page and each acknowledgement to that release.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Page {
        unread: bool,
        after: Option<String>,
        review: Option<String>,
    },
    Acknowledge {
        id: String,
        revision: String,
        review: String,
    },
}

impl Operation {
    fn action(self) -> Result<(AssistantNoticesAction, Option<NonZeroU64>)> {
        Ok(match self {
            Self::Page {
                unread,
                after,
                review,
            } => {
                if after.is_some() && review.is_none() {
                    return Err(Failure::Invalid);
                }
                let action = AssistantNoticesAction::Page {
                    after,
                    limit: ASSISTANT_NOTICES_PAGE,
                    unread_only: unread,
                };
                (action, review.as_deref().map(exact).transpose()?)
            }
            Self::Acknowledge {
                id,
                revision,
                review,
            } => {
                let revision = exact(&revision)?.get();
                if revision == u64::MAX {
                    return Err(Failure::Invalid);
                }
                let action = AssistantNoticesAction::Acknowledge { id, revision };
                (action, Some(exact(&review)?))
            }
        })
    }
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before.
fn exact(text: &str) -> Result<NonZeroU64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| number.to_string() == text)
        .and_then(NonZeroU64::new)
        .ok_or(Failure::Invalid)
}

/// The host admits this path through the conversation right. Whether the
/// notices are released to this device is known only after a read.
fn available(session: &Session) -> bool {
    session
        .permissions
        .as_ref()
        .is_some_and(|grant| grant.capabilities.contains(&Capability::ReadConversation))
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
    let (action, sharing_revision) = serde_json::from_value::<Operation>(operation)
        .map_err(|_| Failure::Invalid)?
        .action()?;
    let continues = sharing_revision.is_some();
    let (written, unread_only, older) = match &action {
        AssistantNoticesAction::Page {
            after, unread_only, ..
        } => (None, *unread_only, after.is_some()),
        AssistantNoticesAction::Acknowledge { id, .. } => (Some(id.clone()), false, false),
    };
    let grant_revision = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    let start = Instant::now();
    let reply = session
        .client
        .notices_if_current(
            &session.selection,
            grant_revision,
            sharing_revision,
            action,
            || {
                session.source.verify().is_ok()
                    && session.binding.current(home)
                    && session.expires > Instant::now()
                    && session
                        .grant_until
                        .is_some_and(|until| until > Instant::now())
            },
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            // A withdrawn grant still ends the view here.
            if matches!(reason, Failure::Denied | Failure::Unsupported)
                && let Err(lost) = session.refresh_permissions().await
                && replaces(written.is_some(), lost)
            {
                return Err(lost);
            }
            return failed(written.as_deref(), continues, reason);
        }
    };
    let left = match lease(session, start, reply.checked_at, reply.expires_at) {
        Ok(left) => left,
        Err(reason) => return failed(written.as_deref(), continues, reason),
    };
    let mut shown = project(&reply.result, unread_only, older)?;
    if written.is_none() {
        shown["review"] = json!(reply.sharing_revision.to_string());
        shown["checked_at"] = json!(reply.checked_at.to_string());
        shown["valid_ms"] = json!(left.as_millis());
    }
    Ok(shown)
}

/// An ended lease means a page that is no longer current. It must not look
/// like a withdrawn grant, which ends the login.
fn lease(
    session: &Session,
    start: Instant,
    checked: jiff::Timestamp,
    expires: jiff::Timestamp,
) -> Result<Duration> {
    let until = grant_deadline(start, checked, expires)
        .map_err(|_| Failure::Page)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(left)
}

/// Whether a failed grant check takes the place of the answer. A passing
/// failure must not hide that an acknowledgement is uncertain.
fn replaces(writes: bool, lost: Failure) -> bool {
    !writes || matches!(lost, Failure::Denied | Failure::Changed)
}

/// The host can refuse the answer after it stored an acknowledgement, so no
/// failure of a write says that nothing happened. A refused further page means
/// that the release or the list has changed.
fn failed(written: Option<&str>, continues: bool, reason: Failure) -> Result<Value> {
    if let Some(id) = written {
        return Ok(json!({"status":"uncertain", "id":id}));
    }
    let status = match reason {
        Failure::Denied if continues => "conflict",
        Failure::Denied => "denied",
        Failure::Unsupported => "unsupported",
        Failure::Offline => "offline",
        Failure::Busy => "busy",
        _ => return Err(reason),
    };
    Ok(json!({"status":status}))
}

/// An unknown count stays null and never becomes zero.
fn project(result: &AssistantNoticesResult, unread_only: bool, older: bool) -> Result<Value> {
    Ok(match result {
        AssistantNoticesResult::Page { rows, next, unread } => json!({
            "status":"notices", "unread_only":unread_only, "older":older,
            "rows":rows.iter().map(project_row).collect::<Result<Vec<_>>>()?,
            "next":next, "unread":unread,
        }),
        AssistantNoticesResult::Acknowledged {
            id,
            acknowledged_at,
            replay,
            ..
        } => json!({
            "status":"acknowledged", "id":id,
            "acknowledged_at":acknowledged_at.to_string(), "replay":replay,
        }),
        AssistantNoticesResult::Conflict {
            id,
            current_revision,
        } => json!({"status":"conflict", "id":id, "gone":current_revision.is_none()}),
        AssistantNoticesResult::Protected { id } => json!({"status":"protected", "id":id}),
    })
}

fn project_row(row: &AssistantNoticeRow) -> Result<Value> {
    let mut value = serde_json::to_value(row).map_err(|_| Failure::Invalid)?;
    for path in ["/revision", "/source/attempt"] {
        if let Some(field) = value.pointer_mut(path)
            && let Some(number) = field.as_u64()
        {
            *field = json!(number.to_string());
        }
    }
    // The page has no use for the internal item of a message.
    if let Some(source) = value.get_mut("source").and_then(Value::as_object_mut) {
        source.remove("item");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn parse(value: Value) -> Result<(AssistantNoticesAction, Option<NonZeroU64>)> {
        serde_json::from_value::<Operation>(value)
            .map_err(|_| Failure::Invalid)?
            .action()
    }

    fn row(change: Value) -> serde_json::Result<AssistantNoticeRow> {
        let mut value = json!({
            "id":"a", "revision":u64::MAX, "kind":"work",
            "created_at":"2026-01-01T00:00:00Z", "protected":false, "text":"Fertig",
        });
        if let (Some(value), Value::Object(change)) = (value.as_object_mut(), change) {
            value.extend(change);
        }
        serde_json::from_value(value)
    }

    #[test]
    fn only_a_page_and_an_exact_acknowledgement_are_accepted() {
        assert!(matches!(
            parse(json!({"op":"page","unread":true})),
            Ok((AssistantNoticesAction::Page { after: None, limit, unread_only: true }, None))
                if limit == ASSISTANT_NOTICES_PAGE
        ));
        assert!(matches!(
            parse(json!({"op":"page","unread":false,"after":"next","review":"7"})),
            Ok((AssistantNoticesAction::Page { after, unread_only: false, .. }, Some(review)))
                if after.as_deref() == Some("next") && review.get() == 7
        ));
        let large = u64::MAX - 1;
        assert!(matches!(
            parse(json!({"op":"acknowledge","id":"a","revision":large.to_string(),"review":"7"})),
            Ok((AssistantNoticesAction::Acknowledge { id, revision }, Some(review)))
                if id == "a" && revision == large && review.get() == 7
        ));
        for invalid in [
            json!({"op":"page"}),
            json!({"op":"page","unread":true,"after":"next"}),
            json!({"op":"page","unread":true,"limit":1}),
            json!({"op":"page","unread":true,"review":7}),
            json!({"op":"page","unread":true,"review":"07"}),
            json!({"op":"acknowledge","id":"a","revision":"1"}),
            json!({"op":"acknowledge","id":"a","revision":1,"review":"7"}),
            json!({"op":"acknowledge","id":"a","revision":"0","review":"7"}),
            json!({"op":"acknowledge","id":"a","revision":"+1","review":"7"}),
            json!({"op":"acknowledge","id":"a","revision":"1","review":"0"}),
            json!({"op":"acknowledge","id":"a","revision":u64::MAX.to_string(),"review":"7"}),
            json!({"op":"acknowledge","id":"a","revision":"1","review":"7","unread":true}),
            json!({"op":"acknowledge_all","review":"7"}),
            Value::Null,
        ] {
            assert!(matches!(parse(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn a_refusal_is_a_status_and_a_lost_acknowledgement_stays_uncertain() {
        for (reason, first, further) in [
            (Failure::Denied, "denied", "conflict"),
            (Failure::Unsupported, "unsupported", "unsupported"),
            (Failure::Offline, "offline", "offline"),
            (Failure::Busy, "busy", "busy"),
        ] {
            for (continues, status) in [(false, first), (true, further)] {
                assert!(matches!(
                    failed(None, continues, reason),
                    Ok(value) if value == json!({"status":status})
                ));
            }
        }
        for reason in [Failure::Changed, Failure::Restart, Failure::Page] {
            assert!(failed(None, false, reason).is_err());
        }
        for reason in [Failure::Denied, Failure::Offline, Failure::Page] {
            assert!(matches!(
                failed(Some("a"), true, reason),
                Ok(value) if value == json!({"status":"uncertain","id":"a"})
            ));
        }
    }

    #[test]
    fn only_a_lost_grant_hides_an_uncertain_acknowledgement() {
        for lost in [Failure::Denied, Failure::Changed] {
            assert!(replaces(true, lost) && replaces(false, lost));
        }
        for passing in [
            Failure::Offline,
            Failure::Busy,
            Failure::Restart,
            Failure::Unsupported,
        ] {
            assert!(!replaces(true, passing) && replaces(false, passing));
        }
    }

    #[test]
    fn numbers_stay_exact_and_unknown_stays_distinct_from_zero() -> TestResult {
        let page = |rows, unread| {
            let result = AssistantNoticesResult::Page {
                rows,
                next: None,
                unread,
            };
            project(&result, true, false).map_err(|_| "readable page")
        };
        assert_eq!(page(Vec::new(), None)?["unread"], Value::Null);
        assert_eq!(page(Vec::new(), Some(0))?["unread"], json!(0));

        let message = harw_types::ItemId::new();
        let shown = page(
            vec![
                row(json!({"source":{"kind":"work","work":"job","attempt":u64::MAX}}))?,
                row(json!({"source":{"kind":"work","work":"job"}}))?,
                row(json!({"source":{"kind":"message","item":message}}))?,
            ],
            Some(3),
        )?;
        assert_eq!(shown["status"], json!("notices"));
        assert_eq!(shown["unread_only"], json!(true));
        assert_eq!(shown["next"], Value::Null);
        let rows = &shown["rows"];
        assert_eq!(rows[0]["revision"], json!(u64::MAX.to_string()));
        assert_eq!(rows[0]["source"]["attempt"], json!(u64::MAX.to_string()));
        assert!(rows[0].get("acknowledged_at").is_none());
        assert!(rows[1]["source"].get("attempt").is_none());
        assert_eq!(rows[2]["source"], json!({"kind":"message"}));
        Ok(())
    }

    #[test]
    fn a_protected_notice_carries_no_content() -> TestResult {
        let hidden = project_row(&row(json!({"protected":true,"text":null}))?)
            .map_err(|_| "readable notice")?;
        assert_eq!(hidden["protected"], json!(true));
        for field in ["title", "text", "source"] {
            assert!(hidden.get(field).is_none(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn a_conflict_tells_whether_the_notice_is_gone() -> TestResult {
        for (current_revision, gone) in [(None, true), (Some(2), false)] {
            let result = AssistantNoticesResult::Conflict {
                id: "a".into(),
                current_revision,
            };
            let shown = project(&result, false, false).map_err(|_| "readable answer")?;
            assert_eq!(shown, json!({"status":"conflict","id":"a","gone":gone}));
        }
        Ok(())
    }
}
