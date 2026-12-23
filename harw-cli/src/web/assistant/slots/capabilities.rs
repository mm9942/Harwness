//! Which tools the server reports for the selected assistant, and why one is
//! missing. Read only: nothing is granted or changed, and a row promises
//! nothing. A failed read says nothing about any tool.

use std::{path::Path, time::Instant};

use harw_tui::hosted::HostedConnector as _;
use harw_types::ContentDigest;
use harwness_sdk::{
    AssistantCapabilitiesAction as Call, AssistantCapabilitiesReply as Reply,
    AssistantCapabilitiesResult as Outcome, AssistantCapabilitySurface as Surface,
    AssistantToolRow as Row, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{BrowserAccess, Capability, Failure, Result, Session};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |_| false,
    run,
};

/// The most pages of one list that are read. A longer one is shown in part.
const MAX_PAGES: usize = 16;

/// Only an answered refusal hides the function.
#[derive(Default)]
pub(crate) struct State {
    missing: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Show { surface: Surface },
}

/// What follows one page of the list.
enum Step {
    /// Read the next page of exactly this list.
    More {
        offset: u16,
        inventory: ContentDigest,
    },
    /// The answer for the page.
    Done(Value),
}

fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [Capability::Discover, Capability::ReadConversation]
            .iter()
            .all(|right| grant.capabilities.contains(right))
    }) && !session.capabilities.missing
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
    let Operation::Show { surface } =
        serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    let mut rows = Vec::new();
    let mut offset = 0;
    let mut first = None;
    let mut pages = 1;
    loop {
        let call = Call::Inspect {
            surface,
            offset,
            inventory: first,
        };
        // One exchange per page. It is never repeated here.
        let reply = session
            .client
            .capabilities_if_current(&session.selection, grant, call, || {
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
            Err(error) if missing(&error) => {
                session.capabilities.missing = true;
                return Ok(json!({"status":"unsupported"}));
            }
            // The error must not become a `Failure`: an unknown one would end
            // the login. Only a withdrawn grant ends the view here.
            Err(_) => {
                session.refresh_permissions().await?;
                return Ok(json!({"status":"unavailable"}));
            }
        };
        match adopt(&mut rows, reply, pages == MAX_PAGES) {
            Step::Done(view) => return Ok(view),
            Step::More {
                offset: next,
                inventory,
            } => {
                offset = next;
                first.get_or_insert(inventory);
                pages += 1;
            }
        }
    }
}

/// Only the refusal of the session itself means a missing function.
fn missing(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                )
    )
}

/// A short page is normal, because the carrier limits its bytes. Only the next
/// offset says whether the list goes on. After a change no row is shown.
fn adopt(collected: &mut Vec<Row>, reply: Reply, last: bool) -> Step {
    let Outcome::View {
        surface,
        mut rows,
        next_offset,
        inventory,
        parity,
    } = reply.result
    else {
        collected.clear();
        return Step::Done(json!({"status":"changed"}));
    };
    collected.append(&mut rows);
    match next_offset {
        Some(offset) if !last => Step::More { offset, inventory },
        // A null parity means that the host made no comparison.
        _ => Step::Done(json!({
            "status":"view", "surface":surface, "checked_at":reply.checked_at,
            "rows":std::mem::take(collected), "parity":parity,
            "partial":next_offset.is_some(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn reply(result: Value) -> serde_json::Result<Reply> {
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub", "issuer_key_fingerprint":vec![1u8; 32],
                              "tenant":"tenant", "user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host", "key_fingerprint":vec![2u8; 32], "epoch":1}
            },
            "definition":{"id":"personal", "revision":1, "digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2,
            "checked_at":"2026-01-02T10:00:00Z", "expires_at":"2026-01-02T10:01:30Z",
            "result":result,
        }))
    }

    fn page(name: &str, next: Option<u16>) -> Value {
        let mut page = json!({"kind":"view", "surface":"work", "inventory":"a1".repeat(32),
            "rows":[{"name":name, "access":{"kind":"direct"}}]});
        if let Some(next) = next {
            page["next_offset"] = json!(next);
        }
        page
    }

    fn done(step: Step) -> Option<Value> {
        match step {
            Step::Done(view) => Some(view),
            Step::More { .. } => None,
        }
    }

    fn operation(value: Value) -> bool {
        serde_json::from_value::<Operation>(value).is_ok()
    }

    #[test]
    fn operations_are_strict() {
        for valid in [
            json!({"op":"show", "surface":"conversation"}),
            json!({"op":"show", "surface":"work"}),
        ] {
            assert!(operation(valid));
        }
        for invalid in [
            json!({"op":"show"}),
            json!({"op":"show", "surface":"all"}),
            json!({"op":"show", "surface":"work", "offset":1}),
            json!({"op":"show", "surface":"work", "inventory":"a1".repeat(32)}),
            json!({"op":"show", "surface":"work", "grant_revision":2}),
            json!({"op":"grant", "surface":"work"}),
            Value::Null,
        ] {
            assert!(!operation(invalid));
        }
    }

    #[test]
    fn the_rows_of_every_page_are_shown_in_order() -> TestResult {
        let mut rows = Vec::new();
        let first = adopt(&mut rows, reply(page("fs.read", Some(1)))?, false);
        assert!(matches!(first, Step::More { offset: 1, .. }));
        let view = done(adopt(&mut rows, reply(page("fs.write", None))?, false));
        let view = view.ok_or("view missing")?;
        assert_eq!(view["status"], json!("view"));
        assert_eq!(view["surface"], json!("work"));
        assert_eq!(view["checked_at"], json!("2026-01-02T10:00:00Z"));
        assert_eq!(
            view["rows"],
            json!([{"name":"fs.read", "access":{"kind":"direct"}},
                   {"name":"fs.write", "access":{"kind":"direct"}}])
        );
        assert_eq!(view["partial"], json!(false));
        // No comparison is null and not a count of zero.
        assert_eq!(view.get("parity"), Some(&Value::Null));
        Ok(())
    }

    #[test]
    fn a_list_that_is_too_long_is_marked_as_a_part() -> TestResult {
        let mut rows = Vec::new();
        let mut result = page("fs.read", Some(1));
        result["parity"] = json!({"baseline":4, "available":1});
        let view = done(adopt(&mut rows, reply(result)?, true)).ok_or("view missing")?;
        assert_eq!(view["partial"], json!(true));
        assert_eq!(view["parity"], json!({"baseline":4, "available":1}));
        Ok(())
    }

    #[test]
    fn a_changed_list_shows_no_row_of_an_earlier_page() -> TestResult {
        let mut rows = Vec::new();
        let first = adopt(&mut rows, reply(page("fs.read", Some(1)))?, false);
        assert!(done(first).is_none());
        let second = adopt(&mut rows, reply(json!({"kind":"changed"}))?, false);
        assert_eq!(done(second), Some(json!({"status":"changed"})));
        assert!(rows.is_empty());
        Ok(())
    }

    #[test]
    fn a_new_login_has_not_been_refused() {
        assert!(!State::default().missing);
    }
}
