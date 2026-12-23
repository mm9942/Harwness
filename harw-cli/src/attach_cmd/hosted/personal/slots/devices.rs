//! Devices with access to the assistant. The list never gives a right. With
//! the management right the host lets this device end the access of another.

use std::time::Instant;

use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::slots::{
        Domain,
        devices::{Action, title},
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::DeviceId;
use harwness_sdk::{
    ASSISTANT_DEVICES_PAGE, AssistantDeviceRight as Right, AssistantDeviceRow as Row,
    AssistantDeviceState as State, AssistantDevicesAction, AssistantDevicesReply,
    AssistantDevicesResult as Outcome,
};
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, projection_deadline,
};
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the access.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.devices(action))
}

fn offer(label: &str, action: Action) -> OptionRow {
    OptionRow {
        label: label.to_owned(),
        command: Command::Domain(Domain::Devices(action)),
        confirmation: None,
    }
}

fn reload(language: UiLanguage) -> OptionRow {
    let label = tr_for(language, "uia_devices.reload", "Reload the list");
    offer(label, Action::Open)
}

impl Chat {
    /// Failure after dispatch never schedules a retry. A lost revocation is
    /// reported as unconfirmed.
    async fn devices(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let page = |after| AssistantDevicesAction::Page {
            after,
            limit: ASSISTANT_DEVICES_PAGE,
        };
        let action = match action {
            Action::Open => page(None),
            Action::Page { after } => page(Some(after)),
            Action::Revoke { device, expected } => AssistantDevicesAction::Revoke {
                device: DeviceId::try_from_str(device).map_err(|_| CHANGED)?,
                expected,
            },
        };
        let failure = if action.writes() {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        };
        let grant = self
            .permissions
            .as_ref()
            .ok_or(UNAVAILABLE)?
            .grant_revision;
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self
            .client
            .devices_if_current(&self.selection, grant, action, || {
                self.store.check().is_ok() && Instant::now() < deadline
            });
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(grant).map_err(|_| failure)?;
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
        self.valid_until = Some(deadline.min(until));
        self.device_report(&reply).map_err(|_| failure.to_owned())
    }

    fn device_report(&self, reply: &AssistantDevicesReply) -> Result<Report, String> {
        let language = self.language;
        let mut report = self.report(
            title(language),
            json!({
                "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
                "expires_at": reply.expires_at, "can_manage": reply.can_manage,
                "result": reply.result,
            }),
        )?;
        let text = match &reply.result {
            Outcome::Page { rows, next } => {
                let (text, options) =
                    device_page(language, rows, next.as_deref(), reply.can_manage);
                report.view.rows.extend(text);
                report.view.options.extend(options);
                return Ok(report);
            }
            Outcome::Revoked { device, .. } => self.translated(
                "uia_devices.revoked",
                "Access revoked: {device}",
                &[("device", device.as_str())],
            ),
            Outcome::Conflict => self
                .label(
                    "uia_devices.conflict",
                    "The entry has changed. Reload the list.",
                )
                .to_owned(),
            Outcome::Protected => self
                .label(
                    "uia_devices.protected",
                    "This access cannot be revoked here.",
                )
                .to_owned(),
        };
        report.view.rows.push(text);
        report.view.options.push(reload(language));
        Ok(report)
    }
}

fn device_page(
    language: UiLanguage,
    rows: &[Row],
    next: Option<&str>,
    can_manage: bool,
) -> (Vec<String>, Vec<OptionRow>) {
    let mut text = vec![
        tr_for(
            language,
            "uia_devices.separate",
            "New access is approved separately.",
        )
        .to_owned(),
    ];
    if !can_manage {
        let hint = tr_for(
            language,
            "uia_devices.read_only",
            "This device can only view access.",
        );
        text.push(hint.to_owned());
    }
    if rows.is_empty() {
        text.push(tr_for(language, "uia_devices.empty", "No devices").to_owned());
    }
    text.extend(rows.iter().map(|row| device_row(language, row)));
    let mut options: Vec<_> = rows
        .iter()
        .filter_map(|row| revocation(language, row))
        .collect();
    if let Some(next) = next {
        options.push(offer(
            tr_for(language, "uia_devices.more", "More devices"),
            Action::Page {
                after: next.to_owned(),
            },
        ));
    }
    options.push(reload(language));
    (text, options)
}

/// The displayed revision goes into the request, so a change in the meantime
/// ends as a conflict. An unknown revision offers nothing.
fn revocation(language: UiLanguage, row: &Row) -> Option<OptionRow> {
    let expected = row.grant_revision.filter(|_| row.can_revoke)?;
    let name = name(row);
    Some(OptionRow {
        label: tr_args_for(
            language,
            "uia_devices.revoke",
            "Revoke access: {device}",
            &[("device", &name)],
        ),
        command: Command::Domain(Domain::Devices(Action::Revoke {
            device: row.device.as_str().to_owned(),
            expected,
        })),
        confirmation: Some(tr_args_for(
            language,
            "uia_devices.revoke_confirm",
            "Revoke access for {device} on {node}? Key {fingerprint}. The device can then no longer use this assistant.",
            &[
                ("device", &name),
                ("node", row.node.as_str()),
                ("fingerprint", &row.fingerprint),
            ],
        )),
    })
}

/// A label is chosen freely, so the exact id always stays visible.
fn name(row: &Row) -> String {
    row.label.as_ref().map_or_else(
        || row.device.as_str().to_owned(),
        |label| format!("{label} ({})", row.device.as_str()),
    )
}

fn device_row(language: UiLanguage, row: &Row) -> String {
    let mut line = name(row);
    if row.current {
        line.push_str(" · ");
        line.push_str(tr_for(language, "uia_devices.this_device", "This device"));
    }
    line.push('\n');
    line.push_str(state(language, row.state));
    // Only these states can have a grant without an end.
    let lasting = matches!(row.state, State::Active | State::Dormant);
    match row.expires_at {
        Some(time) => {
            line.push_str(" · ");
            line.push_str(&tr_args_for(
                language,
                "uia_devices.until",
                "Until {time}",
                &[("time", &time.to_string())],
            ));
        }
        None if lasting => {
            line.push_str(" · ");
            line.push_str(tr_for(
                language,
                "uia_devices.until_revoked",
                "Until revoked",
            ));
        }
        None => {}
    }
    line.push('\n');
    line.push_str(row.node.as_str());
    line.push_str(" · ");
    line.push_str(&tr_args_for(
        language,
        "uia_devices.fingerprint",
        "Key {fingerprint}",
        &[("fingerprint", &row.fingerprint)],
    ));
    if !row.rights.is_empty() {
        let rights: Vec<_> = row
            .rights
            .iter()
            .map(|value| right(language, *value))
            .collect();
        line.push('\n');
        line.push_str(&tr_args_for(
            language,
            "uia_devices.rights",
            "Rights: {rights}",
            &[("rights", &rights.join(", "))],
        ));
    }
    line.push('\n');
    match row.changed_at {
        Some(time) => line.push_str(&tr_args_for(
            language,
            "uia_devices.changed",
            "Changed {time}",
            &[("time", &time.to_string())],
        )),
        None => line.push_str(tr_for(
            language,
            "uia_devices.changed_unknown",
            "Time of last change unknown",
        )),
    }
    line
}

fn state(language: UiLanguage, state: State) -> &'static str {
    let (key, english) = match state {
        State::Missing => ("uia_devices.state_missing", "No access"),
        State::Active => ("uia_devices.state_active", "Access allowed"),
        State::Expired => ("uia_devices.state_expired", "Expired"),
        State::Revoked => ("uia_devices.state_revoked", "Revoked"),
        State::Stale => ("uia_devices.state_stale", "Device binding changed"),
        State::Dormant => (
            "uia_devices.state_dormant",
            "Inactive, not an owner device",
        ),
    };
    tr_for(language, key, english)
}

fn right(language: UiLanguage, right: Right) -> &'static str {
    let (key, english) = match right {
        Right::Discover => ("personal.discover", "Select an assistant"),
        Right::ReadConversation => ("personal.history", "Read history"),
        Right::SendMessage => ("personal.send", "Send messages"),
        Right::Configure => ("personal.configure", "Choose an approved model"),
        Right::ObserveActivity => ("personal.observe", "Check referenced job"),
        Right::DelegateTasks => ("personal.delegate", "Delegate approved jobs"),
        Right::ReadPersonaRevision => ("personal.revision", "Read persona revision"),
        Right::ManageLifecycle => ("personal.operate", "Pause and resume"),
        Right::CancelTasks => ("personal.cancel", "Cancel jobs"),
        Right::SteerTasks => ("personal.steer", "Steer jobs"),
        Right::AnswerApprovals => ("uia_devices.right_answer_approvals", "Answer approvals"),
        Right::ManageDevices => ("uia_devices.right_manage_devices", "Manage devices"),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn row(
        device: &str,
        state: &str,
        revision: Option<u64>,
        revocable: bool,
    ) -> serde_json::Result<Row> {
        let rights = if state == "active" {
            json!(["discover", "manage_devices"])
        } else {
            json!([])
        };
        let mut value = json!({
            "device": device, "node": "node-a", "fingerprint": "ab12cd34", "state": state,
            "rights": rights, "current": false, "can_revoke": revocable,
        });
        if let Some(revision) = revision {
            value["grant_revision"] = json!(revision);
        }
        serde_json::from_value(value)
    }

    #[test]
    fn a_revocation_names_the_device_its_key_and_the_displayed_revision() -> TestResult {
        let mut tablet = row("tablet", "active", Some(4), true)?;
        tablet.label = Some("Kitchen".into());
        let rows = [
            tablet,
            row("laptop", "missing", None, false)?,
            row("phone", "active", Some(9), false)?,
        ];
        let (_, options) = device_page(UiLanguage::English, &rows, Some("next"), true);
        assert_eq!(options.len(), 3);
        let review = options[0].confirmation.as_deref().ok_or("confirmation")?;
        for part in ["Kitchen", "tablet", "node-a", "ab12cd34", "no longer use"] {
            assert!(review.contains(part), "{part}");
        }
        assert!(matches!(
            &options[0].command,
            Command::Domain(Domain::Devices(Action::Revoke { device, expected }))
                if device == "tablet" && expected.get() == 4
        ));
        assert!(matches!(
            &options[1].command,
            Command::Domain(Domain::Devices(Action::Page { after })) if after == "next"
        ));
        assert!(matches!(
            &options[2].command,
            Command::Domain(Domain::Devices(Action::Open))
        ));
        Ok(())
    }

    #[test]
    fn unknown_times_and_missing_rights_are_not_shown_as_values() -> TestResult {
        let language = UiLanguage::English;
        let active = device_row(language, &row("tablet", "active", Some(4), false)?);
        assert!(active.contains("Until revoked"));
        assert!(active.contains("Rights: Select an assistant, Manage devices"));
        assert!(active.contains("Time of last change unknown"));
        let missing = device_row(language, &row("tablet", "missing", None, false)?);
        assert!(missing.contains("No access"));
        assert!(!missing.contains("Until") && !missing.contains("Rights"));
        let (text, options) = device_page(language, &[], None, false);
        assert!(text.iter().any(|line| line == "No devices"));
        assert!(text.iter().any(|line| line.contains("only view")));
        assert_eq!(options.len(), 1);
        Ok(())
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_state_and_right_is_translated() {
        for value in [
            State::Missing,
            State::Active,
            State::Expired,
            State::Revoked,
            State::Stale,
            State::Dormant,
        ] {
            assert_ne!(
                state(UiLanguage::German, value),
                state(UiLanguage::English, value)
            );
        }
        for value in [
            Right::Discover,
            Right::ReadConversation,
            Right::SendMessage,
            Right::Configure,
            Right::ObserveActivity,
            Right::DelegateTasks,
            Right::ReadPersonaRevision,
            Right::ManageLifecycle,
            Right::CancelTasks,
            Right::SteerTasks,
            Right::AnswerApprovals,
            Right::ManageDevices,
        ] {
            assert_ne!(
                right(UiLanguage::German, value),
                right(UiLanguage::English, value)
            );
        }
    }
}
