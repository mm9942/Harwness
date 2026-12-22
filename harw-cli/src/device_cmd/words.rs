//! The words of the device commands, from the same catalog as the question in
//! the chat. Every value from a device or an assistant is made safe to print.

use std::path::Path;

use harw_config::UiLanguage;
use harw_protocol::{
    device_access::{
        Approval, AssistantAccess, Choice, End, FailureCode, Kind, Row, State, Term,
    },
    uia::AssistantCapability,
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::PermissionTier;

use super::clean;

pub(super) const HOUR: u32 = 3600;
pub(super) const DAY: u32 = 24 * HOUR;

/// The texts in one language.
#[derive(Clone, Copy)]
pub(super) struct Words(pub(super) UiLanguage);

impl Words {
    /// The language of the setup. An unreadable setting falls back to English.
    pub(super) fn of(home: &Path) -> Self {
        Self(crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English))
    }

    pub(super) fn text(self, key: &str, english: &'static str) -> String {
        tr_for(self.0, key, english).to_owned()
    }

    pub(super) fn with(self, key: &str, english: &'static str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.0, key, english, args)
    }

    fn field(self, key: &str, english: &'static str, value: &str) -> String {
        self.with(key, english, &[("value", value)])
    }

    pub(super) fn name(row: &Row) -> String {
        clean(&row.subject.label)
    }

    pub(super) fn kind(self, kind: Kind) -> String {
        let (key, english) = match kind {
            Kind::Renewal => (
                "device_access.kind_renewal",
                "A device asks to keep its access to a personal assistant.",
            ),
            Kind::Access => (
                "device_access.kind_access",
                "A device asks for access to a personal assistant.",
            ),
            Kind::Role => ("device_access.kind_role", "A device asks for a role."),
            Kind::Join => (
                "device_access.kind_join",
                "A new device wants to use this server.",
            ),
        };
        self.text(key, english)
    }

    pub(super) fn kind_short(self, kind: Kind) -> String {
        let (key, english) = match kind {
            Kind::Renewal => ("device_access.kind_short_renewal", "Renewal"),
            Kind::Access => ("device_access.kind_short_access", "Access to an assistant"),
            Kind::Role => ("device_access.kind_short_role", "Role"),
            Kind::Join => ("device_access.kind_short_join", "New device"),
        };
        self.text(key, english)
    }

    pub(super) fn state(self, state: State) -> String {
        let (key, english) = match state {
            State::Open => ("device_access.state_open", "waiting"),
            State::Applying => ("device_access.state_applying", "being put into effect"),
            State::Applied => ("device_access.state_applied", "in effect"),
            State::Refused => ("device_access.state_refused", "refused"),
            State::Superseded => ("device_access.state_superseded", "replaced"),
            State::Lapsed => ("device_access.state_lapsed", "not answered in time"),
            State::Failed => ("device_access.state_failed", "failed"),
        };
        self.text(key, english)
    }

    pub(super) fn role(self, role: Option<PermissionTier>) -> String {
        let (key, english) = match role {
            None => ("device_access.role_none", "none"),
            Some(PermissionTier::Observer) => {
                ("device_access.role_observer", "Observer (reads only)")
            }
            Some(PermissionTier::Operator) => {
                ("device_access.role_operator", "Operator (normal use)")
            }
            Some(PermissionTier::Maintainer) => (
                "device_access.role_maintainer",
                "Maintainer (also changes settings)",
            ),
            Some(PermissionTier::Owner) => ("device_access.role_owner", "Owner (all rights)"),
        };
        self.text(key, english)
    }

    pub(super) fn permission(self, permission: AssistantCapability) -> String {
        let (key, english) = match permission {
            AssistantCapability::Discover => (
                "device_access.permission_discover",
                "See that the assistant exists",
            ),
            AssistantCapability::ReadConversation => (
                "device_access.permission_read_conversation",
                "Read the conversation",
            ),
            AssistantCapability::SendMessage => {
                ("device_access.permission_send_message", "Send messages")
            }
            AssistantCapability::Configure => (
                "device_access.permission_configure",
                "Change the assistant's settings",
            ),
            AssistantCapability::ObserveActivity => (
                "device_access.permission_observe_activity",
                "See what the assistant is doing",
            ),
            AssistantCapability::SteerTasks => {
                ("device_access.permission_steer_tasks", "Guide running work")
            }
            AssistantCapability::DelegateTasks => {
                ("device_access.permission_delegate_tasks", "Hand out work")
            }
            AssistantCapability::CancelTasks => {
                ("device_access.permission_cancel_tasks", "Stop running work")
            }
            AssistantCapability::ManageMemory => (
                "device_access.permission_manage_memory",
                "Manage what it remembers",
            ),
            AssistantCapability::ManageDevices => (
                "device_access.permission_manage_devices",
                "Manage the devices of the assistant",
            ),
            AssistantCapability::ManageTriggers => (
                "device_access.permission_manage_triggers",
                "Manage reminders and watches",
            ),
            AssistantCapability::ReadPersonaRevision => (
                "device_access.permission_read_persona_revision",
                "Read the assistant's personality",
            ),
            AssistantCapability::ManageLifecycle => (
                "device_access.permission_manage_lifecycle",
                "Pause and resume the assistant",
            ),
        };
        self.text(key, english)
    }

    pub(super) fn term(self, term: Term) -> String {
        let secs = match term {
            Term::UntilRevoked => {
                return self.text("device_access.until_revoked", "until revoked");
            }
            Term::Seconds(secs) => secs,
        };
        let count = |key: &str, english: &'static str, count: u32| {
            self.with(key, english, &[("count", &count.to_string())])
        };
        match secs {
            DAY => self.text("device_access.term_day", "1 day"),
            secs if secs == 365 * DAY => self.text("device_access.term_year", "1 year"),
            secs if secs % DAY == 0 => count("device_access.term_days", "{count} days", secs / DAY),
            HOUR => self.text("device_access.term_hour", "1 hour"),
            secs if secs % HOUR == 0 => {
                count("device_access.term_hours", "{count} hours", secs / HOUR)
            }
            secs => self.with(
                "device_access.term_exact",
                "{days} d {hours} h {minutes} min {seconds} s",
                &[
                    ("days", &(secs / DAY).to_string()),
                    ("hours", &(secs % DAY / HOUR).to_string()),
                    ("minutes", &(secs % HOUR / 60).to_string()),
                    ("seconds", &(secs % 60).to_string()),
                ],
            ),
        }
    }

    /// An unknown end is named so. It never looks like a date.
    pub(super) fn end(self, end: Option<End>) -> String {
        let unknown = || self.text("device_access.unknown", "not known");
        let unix = match end {
            Some(End::UntilRevoked) => {
                return self.text("device_access.until_revoked", "until revoked");
            }
            Some(End::At(unix)) => unix,
            None => return unknown(),
        };
        let Ok(time) = jiff::Timestamp::from_second(unix) else {
            return unknown();
        };
        let time = time
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M")
            .to_string();
        if unix <= jiff::Timestamp::now().as_second() {
            self.with(
                "device_access.end_past",
                "{time} (ended)",
                &[("time", &time)],
            )
        } else {
            time
        }
    }

    pub(super) fn device(self, label: &str) -> String {
        self.field("device_access.device", "Device: {value}", &clean(label))
    }

    pub(super) fn device_id(self, device: &str) -> String {
        self.field(
            "device_access.device_id",
            "Device ID: {value}",
            &clean(device),
        )
    }

    /// The ID and the key code are always shown in full, to compare them.
    pub(super) fn device_lines(self, row: &Row) -> Vec<String> {
        let subject = &row.subject;
        vec![
            self.device(&subject.label),
            self.device_id(subject.device.as_str()),
            self.key_code(row),
        ]
    }

    fn key_code(self, row: &Row) -> String {
        self.field(
            "device_access.key_code",
            "Key code: {value}",
            &clean(&row.subject.key_code),
        )
    }

    pub(super) fn assistant(self, assistant: &AssistantAccess) -> String {
        self.with(
            "device_access.assistant",
            "Assistant: {name} ({id})",
            &[
                ("name", &clean(&assistant.name)),
                ("id", &clean(assistant.instance.as_str())),
            ],
        )
    }

    pub(super) fn access_end(self, end: End) -> String {
        self.field(
            "device_access.access_end",
            "End of the access: {value}",
            &self.end(Some(end)),
        )
    }

    fn permissions(self, permissions: &[AssistantCapability]) -> impl Iterator<Item = String> {
        permissions
            .iter()
            .map(move |permission| format!("  - {}", self.permission(*permission)))
    }

    fn membership(self, row: &Row) -> Option<String> {
        row.needs_membership.then(|| {
            self.text(
                "device_access.membership",
                "An approval also counts this device as yours.",
            )
        })
    }

    pub(super) fn withheld(self, withheld: &[AssistantCapability]) -> Option<String> {
        (!withheld.is_empty()).then(|| {
            let names: Vec<String> = withheld
                .iter()
                .map(|permission| self.permission(*permission))
                .collect();
            self.field(
                "device_access.withheld",
                "Only for owner devices, therefore left out: {value}",
                &names.join(", "),
            )
        })
    }

    pub(super) fn only_refuse(self) -> String {
        self.text(
            "device_access.only_refuse",
            "This request cannot be approved as it is.",
        )
    }

    /// Everything the request itself says.
    pub(super) fn request(self, row: &Row) -> Vec<String> {
        let mut lines = vec![self.kind(row.kind)];
        lines.extend(self.device_lines(row));
        lines.push(self.field(
            "device_access.current_role",
            "Current role: {value}",
            &self.role(row.current_role),
        ));
        if let Some(role) = row.requested_role {
            lines.push(self.field(
                "device_access.requested_role",
                "Requested role: {value}",
                &self.role(Some(role)),
            ));
        }
        if let Some(assistant) = &row.assistant {
            lines.push(self.assistant(assistant));
            lines.push(self.text(
                "device_access.requested_permissions",
                "Requested permissions:",
            ));
            lines.extend(self.permissions(&assistant.permissions));
        }
        if row.kind != Kind::Join {
            lines.push(self.current_end(row));
        }
        lines.extend(self.membership(row));
        lines
    }

    fn current_end(self, row: &Row) -> String {
        self.field(
            "device_access.current_end",
            "Current end: {value}",
            &self.end(row.current_end),
        )
    }

    pub(super) fn suggested(self, term: Term) -> String {
        self.field(
            "device_access.suggested_duration",
            "Suggested duration: {value}",
            &self.term(term),
        )
    }

    /// One row of the list.
    pub(super) fn listed(self, row: &Row) -> Vec<String> {
        let mut lines = vec![
            format!("{}: {}", self.kind_short(row.kind), self.state(row.state)),
            self.field(
                "device_access.request_id",
                "Request ID: {value}",
                row.id.as_str(),
            ),
            self.device(&row.subject.label),
            self.key_code(row),
        ];
        match row.decision.as_ref().and_then(|decision| decision.end) {
            Some(end) if matches!(row.kind, Kind::Role | Kind::Join) => lines.push(self.field(
                "device_access.role_end",
                "End of the role: {value}",
                &self.end(Some(end)),
            )),
            Some(end) => lines.push(self.access_end(end)),
            // A new device has no access that could end.
            None if row.kind == Kind::Join => {}
            None => lines.push(self.current_end(row)),
        }
        lines
    }

    pub(super) fn approval(self, row: &Row, approval: &Approval) -> Vec<String> {
        let role = match approval.role {
            Some(role) => self.field("device_access.role", "Role: {value}", &self.role(Some(role))),
            None => self.field(
                "device_access.role_unchanged",
                "Role: {value} (unchanged)",
                &self.role(row.current_role),
            ),
        };
        let mut lines = vec![role];
        if let Some(assistant) = &approval.assistant {
            lines.push(self.assistant(assistant));
            lines.push(self.text("device_access.permissions", "Permissions:"));
            lines.extend(self.permissions(&assistant.permissions));
        }
        lines.push(if approval.approvals {
            self.text(
                "device_access.approvals_yes",
                "May answer approval questions: yes",
            )
        } else {
            self.text(
                "device_access.approvals_no",
                "May answer approval questions: no",
            )
        });
        lines.push(self.field(
            "device_access.duration",
            "Duration: {value}",
            &self.term(approval.term),
        ));
        indented(lines)
    }

    /// What the device has now and what a decision gives it.
    pub(super) fn effect(
        self,
        row: &Row,
        before: Option<&Approval>,
        after: &Choice,
    ) -> Vec<String> {
        let mut lines = vec![self.text("device_access.before", "Now:")];
        lines.extend(match before {
            Some(before) => self.approval(row, before),
            None if row.kind == Kind::Join => indented(vec![self.field(
                "device_access.current_role",
                "Current role: {value}",
                &self.role(None),
            )]),
            None => indented(vec![
                self.text(
                    "device_access.before_unshown",
                    "The present access cannot be shown as an approval.",
                ),
                self.field(
                    "device_access.current_role",
                    "Current role: {value}",
                    &self.role(row.current_role),
                ),
                self.current_end(row),
            ]),
        });
        lines.push(self.text("device_access.after", "Afterwards:"));
        match after {
            Choice::Refuse => lines.extend(indented(vec![self.text(
                "device_access.after_refuse",
                "The request is refused. The present access stays as it is.",
            )])),
            Choice::Approve(after) => {
                lines.extend(self.approval(row, after));
                lines.extend(self.membership(row));
            }
        }
        lines
    }

    /// One line about a request whose state was read.
    pub(super) fn result(self, row: &Row) -> String {
        let (key, english) = match row.state {
            State::Open => (
                "device_access.result_open",
                "{name}: nothing has been decided yet. The request is asked again.",
            ),
            State::Applying => (
                "device_access.result_applying",
                "{name}: the approval is recorded. The server is putting it into effect.",
            ),
            State::Applied => (
                "device_access.result_applied",
                "{name}: the access is approved and in effect.",
            ),
            State::Refused => (
                "device_access.result_refused",
                "{name}: the request is refused.",
            ),
            State::Superseded => (
                "device_access.result_superseded",
                "{name}: the request was replaced by a newer change.",
            ),
            State::Lapsed => (
                "device_access.result_lapsed",
                "{name}: the time for this request is over.",
            ),
            State::Failed => {
                let failure = row.decision.as_ref().and_then(|decision| decision.failure);
                return self.failure(row, failure.unwrap_or(FailureCode::Internal));
            }
        };
        self.with(key, english, &[("name", &Self::name(row))])
    }

    pub(super) fn failure(self, row: &Row, failure: FailureCode) -> String {
        let (key, english) = match failure {
            FailureCode::SubjectChanged => (
                "device_access.failed_subject_changed",
                "{name}: the approval did not take effect, because the device or its rights changed.",
            ),
            FailureCode::Revoked => (
                "device_access.failed_revoked",
                "{name}: the approval did not take effect, because the device was removed.",
            ),
            FailureCode::RestartRequired => (
                "device_access.failed_restart_required",
                "{name}: the approval takes effect only after a restart of the server.",
            ),
            FailureCode::Storage => (
                "device_access.failed_storage",
                "{name}: the approval did not take effect, because the server could not save it.",
            ),
            FailureCode::Internal => (
                "device_access.failed_internal",
                "{name}: the approval did not take effect, because of an error on the server.",
            ),
        };
        self.with(key, english, &[("name", &Self::name(row))])
    }
}

fn indented(lines: Vec<String>) -> Vec<String> {
    lines.into_iter().map(|line| format!("  {line}")).collect()
}
