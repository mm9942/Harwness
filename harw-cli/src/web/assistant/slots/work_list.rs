//! Jobs of the assistant and their state. This function only reads. The host
//! selectors in `work`, `after` and `next` are opaque and grant nothing: the
//! host resolves them against the selected instance. Never log or parse them.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    ASSISTANT_WORK_PAGE, AssistantWorkDetail, AssistantWorkFilter, AssistantWorkListAction,
    AssistantWorkListResult, AssistantWorkRow,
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

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Page {
        state: Option<AssistantWorkFilter>,
        after: Option<String>,
    },
    Detail {
        work: String,
    },
}

/// The host admits this path through the conversation right and checks the
/// activity right on every read.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [Capability::ObserveActivity, Capability::ReadConversation]
            .iter()
            .all(|right| grant.capabilities.contains(right))
    })
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(read(session, home, operation))
}

async fn read(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    let grant_revision = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    let (action, filter, older) = match operation {
        Operation::Page { state, after } => {
            let older = after.is_some();
            let action = AssistantWorkListAction::Page {
                state,
                after,
                limit: ASSISTANT_WORK_PAGE,
            };
            (action, state, older)
        }
        Operation::Detail { work } => (AssistantWorkListAction::Detail { work }, None, false),
    };
    let start = Instant::now();
    let reply = session
        .client
        .work_list_if_current(&session.selection, grant_revision, action, || {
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
            // The header reads on its own. A host without this function must
            // therefore neither end the login nor close the conversation.
            return unavailable(reason).map(|status| json!({"status":status}));
        }
    };
    let until = grant_deadline(start, reply.checked_at, reply.expires_at)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let result = project(&reply.result, filter, older)?;
    let presence = serde_json::to_value(&reply.presence).map_err(|_| Failure::Invalid)?;
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(json!({
        "status":"ready", "checked_at":reply.checked_at.to_string(),
        "valid_ms":left.as_millis(), "presence":presence, "result":result,
    }))
}

fn unavailable(reason: Failure) -> Result<&'static str> {
    match reason {
        Failure::Denied => Ok("denied"),
        Failure::Unsupported => Ok("unsupported"),
        Failure::Offline => Ok("offline"),
        Failure::Busy => Ok("busy"),
        _ => Err(reason),
    }
}

fn project(
    result: &AssistantWorkListResult,
    filter: Option<AssistantWorkFilter>,
    older: bool,
) -> Result<Value> {
    Ok(match result {
        AssistantWorkListResult::Page { rows, next, gaps } => json!({
            "kind":"page", "state":filter, "older":older,
            "rows":rows.iter().map(project_row).collect::<Result<Vec<_>>>()?,
            "next":next, "gaps":gaps,
        }),
        AssistantWorkListResult::Detail { detail } => {
            json!({"kind":"detail", "detail":project_detail(detail)?})
        }
    })
}

/// JavaScript loses digits of a large integer, so it gets a decimal string.
/// An absent value stays absent and never becomes zero.
fn decimal(value: &mut Value, path: &str) {
    if let Some(field) = value.pointer_mut(path)
        && let Some(number) = field.as_u64()
    {
        *field = json!(number.to_string());
    }
}

fn project_row(row: &AssistantWorkRow) -> Result<Value> {
    let mut value = serde_json::to_value(row).map_err(|_| Failure::Invalid)?;
    decimal(&mut value, "/revision");
    Ok(value)
}

fn project_detail(detail: &AssistantWorkDetail) -> Result<Value> {
    let mut value = serde_json::to_value(detail).map_err(|_| Failure::Invalid)?;
    for path in [
        "/row/revision",
        "/result/revision",
        "/attribution/budget/tokens",
        "/attribution/budget/cost_micro_usd",
        "/attribution/budget/wall_seconds",
        "/attribution/usage/tokens",
        "/attribution/usage/cost_micro_usd",
        "/attribution/usage/wall_seconds",
    ] {
        decimal(&mut value, path);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value) -> serde_json::Result<Operation> {
        serde_json::from_value(value)
    }

    fn row(count: Option<u32>) -> serde_json::Result<AssistantWorkRow> {
        let mut value = json!({
            "work":"job", "kind":"job", "state":"outcome_unknown", "revision":u64::MAX,
            "updated_at":"2026-01-01T00:00:00Z",
        });
        if let Some(count) = count {
            value["evidence_count"] = json!(count);
        }
        serde_json::from_value(value)
    }

    #[test]
    fn only_the_two_reads_are_accepted() {
        for valid in [
            json!({"op":"page"}),
            json!({"op":"page","state":"running"}),
            json!({"op":"page","state":"finished","after":"next"}),
        ] {
            assert!(matches!(parse(valid), Ok(Operation::Page { .. })));
        }
        assert!(matches!(
            parse(json!({"op":"detail","work":"job"})),
            Ok(Operation::Detail { work }) if work == "job"
        ));
        for invalid in [
            json!({"op":"cancel","work":"job"}),
            json!({"op":"page","limit":1}),
            json!({"op":"page","state":"all"}),
            json!({"op":"detail"}),
            json!({"op":"detail","work":"job","after":"next"}),
            Value::Null,
        ] {
            assert!(parse(invalid).is_err());
        }
    }

    #[test]
    fn a_missing_function_is_a_status_and_never_ends_the_login() {
        for (reason, status) in [
            (Failure::Denied, "denied"),
            (Failure::Unsupported, "unsupported"),
            (Failure::Offline, "offline"),
            (Failure::Busy, "busy"),
        ] {
            assert!(matches!(unavailable(reason), Ok(found) if found == status));
        }
        for reason in [Failure::Changed, Failure::Restart, Failure::Invalid] {
            assert!(unavailable(reason).is_err());
        }
    }

    #[test]
    fn large_numbers_stay_exact_and_unknown_stays_distinct_from_zero()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let project = |rows| {
            let result = AssistantWorkListResult::Page {
                rows,
                next: None,
                gaps: Vec::new(),
            };
            project(&result, None, false).map_err(|_| "readable page")
        };
        let page = project(vec![row(None)?, row(Some(0))?])?;
        assert_eq!(page["state"], Value::Null);
        assert_eq!(page["next"], Value::Null);
        assert_eq!(page["older"], json!(false));
        assert_eq!(page["rows"][0]["revision"], json!(u64::MAX.to_string()));
        assert_eq!(page["rows"][0]["state"], json!("outcome_unknown"));
        assert!(page["rows"][0].get("evidence_count").is_none());
        assert_eq!(page["rows"][1]["evidence_count"], json!(0));

        let detail: AssistantWorkDetail = serde_json::from_value(json!({
            "row":row(None)?, "history":[], "evidence":[], "gaps":[],
            "attribution":{
                "budget":{"tokens":u64::MAX, "cost_micro_usd":0},
                "usage":{"wall_seconds":7, "web_requests":3},
            },
        }))?;
        let detail = project_detail(&detail).map_err(|_| "readable detail")?;
        assert_eq!(detail["row"]["revision"], json!(u64::MAX.to_string()));
        assert!(detail.get("result").is_none());
        let budget = &detail["attribution"]["budget"];
        assert_eq!(budget["tokens"], json!(u64::MAX.to_string()));
        assert_eq!(budget["cost_micro_usd"], json!("0"));
        assert!(budget.get("wall_seconds").is_none());
        let usage = &detail["attribution"]["usage"];
        assert_eq!(usage["wall_seconds"], json!("7"));
        assert_eq!(usage["web_requests"], json!(3));
        assert!(usage.get("tokens").is_none());
        Ok(())
    }
}
