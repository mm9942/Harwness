//! Devices that may use the selected assistant. A device with the management
//! right can end the access of another one. This function never gives a right.
//! A revocation without an answer stays uncertain and is never repeated here.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harw_types::DeviceId;
use harwness_sdk::{
    ASSISTANT_DEVICES_PAGE, AssistantDeviceRow, AssistantDeviceState, AssistantDevicesAction,
    AssistantDevicesResult,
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
    Page { after: Option<String> },
    Revoke { device: String, expected: String },
}

impl Operation {
    fn action(self) -> Result<AssistantDevicesAction> {
        Ok(match self {
            Self::Page { after } => AssistantDevicesAction::Page {
                after,
                limit: ASSISTANT_DEVICES_PAGE,
            },
            Self::Revoke { device, expected } => AssistantDevicesAction::Revoke {
                device: DeviceId::try_from_str(device).map_err(|_| Failure::Invalid)?,
                expected: revision(&expected)?,
            },
        })
    }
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

/// The host admits this path through the conversation rights. Whether the
/// device may also revoke is reported only in the answer.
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
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(visit(session, home, operation))
}

async fn visit(session: &mut Session, home: &Path, operation: Value) -> Result<Value> {
    let action = serde_json::from_value::<Operation>(operation)
        .map_err(|_| Failure::Invalid)?
        .action()?;
    let writes = action.writes();
    let continues = matches!(&action, AssistantDevicesAction::Page { after: Some(_), .. });
    let grant_revision = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    let start = Instant::now();
    let reply = session
        .client
        .devices_if_current(&session.selection, grant_revision, action, || {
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
            if matches!(reason, Failure::Denied | Failure::Unsupported)
                && let Err(lost) = session.refresh_permissions().await
                && (!writes || matches!(lost, Failure::Denied | Failure::Changed))
            {
                return Err(lost);
            }
            return failed(writes, continues, reason).map(|status| json!({"status":status}));
        }
    };
    let (rows, next) = match &reply.result {
        AssistantDevicesResult::Page { rows, next } => (rows, next),
        AssistantDevicesResult::Revoked { device, revision } => {
            return Ok(json!({
                "status":"revoked", "device":device, "revision":revision.to_string(),
            }));
        }
        AssistantDevicesResult::Conflict => return Ok(json!({"status":"conflict"})),
        AssistantDevicesResult::Protected => return Ok(json!({"status":"protected"})),
    };
    let until = grant_deadline(start, reply.checked_at, reply.expires_at)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(json!({
        "status":"devices", "can_manage":reply.can_manage, "valid_ms":left.as_millis(),
        "rows":rows.iter().map(project).collect::<Vec<_>>(), "next":next,
    }))
}

/// A missing function must neither end the login nor close the conversation,
/// and a revocation without an answer may have taken effect. The host refuses
/// a further page when its cursor no longer names a device, so only the list
/// has changed.
fn failed(writes: bool, continues: bool, reason: Failure) -> Result<&'static str> {
    match reason {
        _ if writes => Ok("uncertain"),
        Failure::Denied if continues => Ok("conflict"),
        Failure::Denied | Failure::Unsupported | Failure::Invalid => Ok("unavailable"),
        _ => Err(reason),
    }
}

/// An absent value stays null and never becomes zero or an empty text.
fn project(row: &AssistantDeviceRow) -> Value {
    let lasting = matches!(
        row.state,
        AssistantDeviceState::Active | AssistantDeviceState::Dormant
    );
    json!({
        "device":row.device, "node":row.node, "label":row.label,
        "fingerprint":row.fingerprint, "state":row.state, "rights":row.rights,
        "revision":row.grant_revision.map(|revision| revision.to_string()),
        "expires_at":row.expires_at.map(|time| time.to_string()),
        "until_revoked":lasting && row.expires_at.is_none(),
        "changed_at":row.changed_at.map(|time| time.to_string()),
        "current":row.current, "can_revoke":row.can_revoke,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn parse(value: Value) -> Result<AssistantDevicesAction> {
        serde_json::from_value::<Operation>(value)
            .map_err(|_| Failure::Invalid)?
            .action()
    }

    #[test]
    fn only_a_page_and_an_exact_revocation_are_accepted() {
        assert!(matches!(
            parse(json!({"op":"page","after":null})),
            Ok(AssistantDevicesAction::Page { after: None, limit }) if limit == ASSISTANT_DEVICES_PAGE
        ));
        assert!(matches!(
            parse(json!({"op":"page","after":"next"})),
            Ok(AssistantDevicesAction::Page { after: Some(after), .. }) if after == "next"
        ));
        let large = u64::MAX - 1;
        assert!(matches!(
            parse(json!({"op":"revoke","device":"tablet","expected":large.to_string()})),
            Ok(AssistantDevicesAction::Revoke { device, expected })
                if device.as_str() == "tablet" && expected.get() == large
        ));
        for invalid in [
            json!({"op":"page","after":7}),
            json!({"op":"page","after":null,"limit":1}),
            json!({"op":"grant","device":"tablet","expected":"3"}),
            json!({"op":"revoke","device":"tablet"}),
            json!({"op":"revoke","device":"","expected":"3"}),
            json!({"op":"revoke","device":"tablet","expected":3}),
            json!({"op":"revoke","device":"tablet","expected":"0"}),
            json!({"op":"revoke","device":"tablet","expected":"+3"}),
            json!({"op":"revoke","device":"tablet","expected":"03"}),
            json!({"op":"revoke","device":"tablet","expected":u64::MAX.to_string()}),
            json!({"op":"revoke","device":"tablet","expected":"3","rights":[]}),
            Value::Null,
        ] {
            assert!(matches!(parse(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn a_lost_revocation_is_uncertain_and_a_missing_function_only_a_status() {
        for reason in [Failure::Offline, Failure::Denied, Failure::Busy] {
            assert!(matches!(failed(true, false, reason), Ok("uncertain")));
        }
        for reason in [Failure::Denied, Failure::Unsupported, Failure::Invalid] {
            assert!(matches!(failed(false, false, reason), Ok("unavailable")));
        }
        for continues in [false, true] {
            assert!(matches!(
                failed(false, continues, Failure::Offline),
                Err(Failure::Offline)
            ));
        }
    }

    #[test]
    fn a_refused_further_page_means_a_changed_list() {
        assert!(matches!(
            failed(false, true, Failure::Denied),
            Ok("conflict")
        ));
        assert!(matches!(
            failed(false, true, Failure::Unsupported),
            Ok("unavailable")
        ));
    }

    #[test]
    fn unknown_values_stay_null_and_revisions_exact() -> TestResult {
        let row = |value| serde_json::from_value::<AssistantDeviceRow>(value);
        let active = project(&row(json!({
            "device":"tablet", "node":"tablet-node", "label":"Tablet",
            "fingerprint":"ab12cd34", "state":"active", "rights":["discover"],
            "grant_revision":u64::MAX, "changed_at":"2026-01-01T00:00:00Z",
            "current":false, "can_revoke":true,
        }))?);
        assert_eq!(active["revision"], json!(u64::MAX.to_string()));
        assert_eq!(active["until_revoked"], json!(true));
        assert_eq!(active["expires_at"], Value::Null);
        assert_eq!(active["rights"], json!(["discover"]));
        let missing = project(&row(json!({
            "device":"laptop", "node":"laptop-node", "fingerprint":"ab12cd34",
            "state":"missing", "rights":[], "current":false, "can_revoke":false,
        }))?);
        for field in ["label", "revision", "expires_at", "changed_at"] {
            assert_eq!(missing.get(field), Some(&Value::Null), "{field}");
        }
        assert_eq!(missing["until_revoked"], json!(false));
        assert_eq!(missing["state"], json!("missing"));
        Ok(())
    }
}
