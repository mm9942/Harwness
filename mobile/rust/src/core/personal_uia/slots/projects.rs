//! Projects with their own memory as one assistant sees them. All IDs are
//! selections and grant nothing. The conversation of a project is read, sent
//! to and followed through the returned thread like a named one. A refusal
//! never leads to another conversation.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use crate::core::project_memory::{MobileProjectMemorySettings, MobileProjectMemoryState};

#[cfg(feature = "onion")]
use {
    super::super::valid_interval,
    harw_protocol::{
        project_memory::ProjectId,
        uia::{
            AssistantCapability, AssistantPermissionsRequest, AssistantProjectAction,
            AssistantProjectRefusal, AssistantProjectRequest, AssistantProjectResult,
            AssistantProjectRow,
        },
    },
    std::{
        num::NonZeroU64,
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Only the conversation right counts here. An older host is noticed only on
/// the first read, which then answers `Unsupported`.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantProjectRow {
    /// A selection that grants nothing.
    pub project_id: String,
    /// For `thread_conversation`, `thread_live_reply` and sending, never for
    /// `remember_thread`.
    pub thread: String,
    pub label: String,
    /// The one `StartEmpty` must name.
    pub revision: u64,
    pub state: MobileProjectMemoryState,
    /// `None` = not known, never off.
    pub settings: Option<MobileProjectMemorySettings>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantProjectsCommand {
    Load,
    /// The conversation of one project. It can be repeated.
    Open {
        project_id: String,
    },
    /// A new, empty memory and conversation after a delete.
    StartEmpty {
        project_id: String,
        expected_revision: u64,
    },
}

/// Why the host did not answer with a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantProjectRefusal {
    /// The one answer for unknown and foreign projects.
    Unknown,
    Locked,
    Deleting,
    Deleted,
    Unavailable,
    TooMany,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantProjectsResult {
    View {
        rows: Vec<MobileAssistantProjectRow>,
    },
    Opened {
        row: MobileAssistantProjectRow,
    },
    Started {
        row: MobileAssistantProjectRow,
    },
    /// The project changed since it was read. Nothing was changed now, so load
    /// the list again.
    Changed,
    Refused {
        reason: MobileAssistantProjectRefusal,
    },
    /// This device may read but not send here.
    Protected,
}

/// One answer. Without the status `Ready` the result is empty, which says
/// nothing about any project.
#[derive(uniffi::Record)]
pub struct MobileAssistantProjectsPage {
    pub status: Status,
    /// Zero for an answer to `Open` or `StartEmpty` that arrived too late.
    pub valid_for_millis: u64,
    /// Whether this device may send. It says something only with `Ready`.
    pub writable: bool,
    pub result: Option<MobileAssistantProjectsResult>,
}

impl MobileAssistantProjectsPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            writable: false,
            result: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// The projects of this assistant. `Open` can be repeated. After
    /// `Unconfirmed` a `StartEmpty` may have taken effect: load the list and
    /// never repeat it automatically.
    pub async fn assistant_projects(
        &self,
        command: MobileAssistantProjectsCommand,
    ) -> MobileAssistantProjectsPage {
        #[cfg(feature = "onion")]
        {
            self.step_projects(command)
                .await
                .unwrap_or_else(MobileAssistantProjectsPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = command;
            MobileAssistantProjectsPage::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
fn action(command: MobileAssistantProjectsCommand) -> Result<AssistantProjectAction, Status> {
    let project = |id: String| ProjectId::parse(&id).map_err(|_| Status::Denied);
    Ok(match command {
        MobileAssistantProjectsCommand::Load => AssistantProjectAction::List {},
        MobileAssistantProjectsCommand::Open { project_id } => AssistantProjectAction::Open {
            project_id: project(project_id)?,
        },
        MobileAssistantProjectsCommand::StartEmpty {
            project_id,
            expected_revision,
        } => AssistantProjectAction::StartEmpty {
            project_id: project(project_id)?,
            expected_revision,
        },
    })
}

/// What a failed exchange means for the action. The rights were read just
/// before, so a refusal means that the host does not have the function.
#[cfg(feature = "onion")]
fn failed(status: Status, action: &AssistantProjectAction) -> Status {
    use AssistantProjectAction as Action;
    match (status, action) {
        // The host can still refuse after it stored the change.
        (Status::Denied | Status::Revoked, Action::StartEmpty { .. }) => Status::Unconfirmed,
        (Status::Denied, _) => Status::Unsupported,
        (Status::Revoked, Action::List {}) => Status::Unavailable,
        (Status::Revoked, Action::Open { .. }) => Status::RefreshRequired,
        (status, _) => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The current grant and the time it allows. A device without the right to
    /// send may still see the list, and the host refuses the rest.
    async fn projects_grant(&self, started: Instant) -> Result<(NonZeroU64, Instant), Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let permissions = self
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
            )
            .await?;
        let required = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
        ];
        if !required
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        Ok((
            permissions.grant_revision,
            started + Duration::from_millis(budget),
        ))
    }

    /// Sends one action once, with a grant read for exactly this call.
    async fn step_projects(
        &self,
        command: MobileAssistantProjectsCommand,
    ) -> Result<MobileAssistantProjectsPage, Status> {
        let started = Instant::now();
        let action = action(command)?;
        let (grant_revision, until) = self.projects_grant(started).await?;
        let request = AssistantProjectRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action: action.clone(),
        };
        request.validate().map_err(|_| Status::Denied)?;
        // Opening is idempotent, so its lost answer leaves nothing uncertain.
        let starts = matches!(action, AssistantProjectAction::StartEmpty { .. });
        let reply = self
            .exchange_project(request, (starts, Some(until)))
            .await
            .map_err(|status| failed(status, &action))?;
        let valid = valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS);
        let live = Instant::now() < started + Duration::from_millis(valid) && self.reader.current();
        if !live && matches!(action, AssistantProjectAction::List {}) {
            return Err(Status::RefreshRequired);
        }
        Ok(MobileAssistantProjectsPage {
            status: Status::Ready,
            valid_for_millis: if live { valid } else { 0 },
            writable: reply.writable,
            result: Some(reply.result.into()),
        })
    }
}

#[cfg(feature = "onion")]
impl From<AssistantProjectRow> for MobileAssistantProjectRow {
    fn from(row: AssistantProjectRow) -> Self {
        Self {
            project_id: row.project_id.as_str().to_owned(),
            thread: row.thread.as_str().to_owned(),
            label: row.label,
            revision: row.revision,
            state: row.state.into(),
            settings: row.settings.map(Into::into),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantProjectRefusal> for MobileAssistantProjectRefusal {
    fn from(reason: AssistantProjectRefusal) -> Self {
        match reason {
            AssistantProjectRefusal::Unknown => Self::Unknown,
            AssistantProjectRefusal::Locked => Self::Locked,
            AssistantProjectRefusal::Deleting => Self::Deleting,
            AssistantProjectRefusal::Deleted => Self::Deleted,
            AssistantProjectRefusal::Unavailable => Self::Unavailable,
            AssistantProjectRefusal::TooMany => Self::TooMany,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantProjectResult> for MobileAssistantProjectsResult {
    fn from(result: AssistantProjectResult) -> Self {
        match result {
            AssistantProjectResult::View { rows } => Self::View {
                rows: rows.into_iter().map(Into::into).collect(),
            },
            AssistantProjectResult::Opened { row } => Self::Opened { row: row.into() },
            AssistantProjectResult::Started { row } => Self::Started { row: row.into() },
            AssistantProjectResult::Conflict { .. } => Self::Changed,
            AssistantProjectResult::Refused { reason } => Self::Refused {
                reason: reason.into(),
            },
            AssistantProjectResult::Protected {} => Self::Protected,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use MobileAssistantProjectsCommand as Command;
    use MobileAssistantProjectsResult as Shown;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn project_id() -> String {
        "a1".repeat(16)
    }

    fn thread() -> String {
        format!("project-{}", "b2".repeat(32))
    }

    /// Only an isolated memory has settings.
    fn row(state: &str) -> Value {
        let mut row = json!({
            "project_id":project_id(), "part_id":"b2".repeat(32), "thread":thread(),
            "label":"Notes", "revision":3, "state":state
        });
        if state == "isolated" {
            row["settings"] = json!({"read_general":true,"include_unknown_origin":false,
                                     "read_projects":false,"released":true});
        }
        row
    }

    fn shown_row(state: &str) -> Result<MobileAssistantProjectRow, serde_json::Error> {
        Ok(serde_json::from_value::<AssistantProjectRow>(row(state))?.into())
    }

    fn shown(result: Value) -> Result<Shown, serde_json::Error> {
        Ok(serde_json::from_value::<AssistantProjectResult>(result)?.into())
    }

    fn every_action() -> Result<[AssistantProjectAction; 3], Box<dyn std::error::Error>> {
        let project = ProjectId::parse(&project_id())?;
        Ok([
            AssistantProjectAction::List {},
            AssistantProjectAction::Open {
                project_id: project.clone(),
            },
            AssistantProjectAction::StartEmpty {
                project_id: project,
                expected_revision: 3,
            },
        ])
    }

    #[test]
    fn a_row_keeps_its_state_and_unknown_settings_stay_unknown() -> TestResult {
        use MobileProjectMemoryState as State;
        for (wire, state) in [
            ("isolated", State::Isolated),
            ("locked", State::Locked),
            ("deleting", State::Deleting),
            ("deleted", State::Deleted),
            ("unavailable", State::Unavailable),
            ("from_a_newer_host", State::Unknown),
        ] {
            let row = shown_row(wire)?;
            assert_eq!(row.state, state);
            assert_eq!(row.settings.is_some(), state == State::Isolated);
            assert!(row.project_id == project_id() && row.label == "Notes" && row.revision == 3);
        }
        let settings = shown_row("isolated")?.settings.ok_or("settings missing")?;
        assert!(settings.read_general && settings.released);
        assert!(!settings.include_unknown_origin && !settings.read_projects);
        Ok(())
    }

    #[test]
    fn the_thread_of_a_row_selects_exactly_its_conversation() -> TestResult {
        let row = shown_row("isolated")?;
        assert_eq!(row.thread, thread());
        let selected = super::super::threads::thread_id(&row.thread).ok_or("thread refused")?;
        assert_eq!(selected.as_str(), row.thread);
        Ok(())
    }

    #[test]
    fn every_result_keeps_its_meaning() -> TestResult {
        use MobileAssistantProjectRefusal as Refusal;
        let open = shown_row("isolated")?;
        let view = shown(json!({"kind":"view","rows":[row("isolated"), row("deleted")]}))?;
        assert!(
            view == Shown::View {
                rows: vec![open.clone(), shown_row("deleted")?]
            }
        );
        let opened = shown(json!({"kind":"opened","row":row("isolated")}))?;
        assert!(opened == Shown::Opened { row: open.clone() });
        let started = shown(json!({"kind":"started","row":row("isolated")}))?;
        assert!(started == Shown::Started { row: open });
        assert!(shown(json!({"kind":"conflict","revision":4}))? == Shown::Changed);
        assert!(shown(json!({"kind":"protected"}))? == Shown::Protected);
        for (wire, reason) in [
            ("unknown", Refusal::Unknown),
            ("locked", Refusal::Locked),
            ("deleting", Refusal::Deleting),
            ("deleted", Refusal::Deleted),
            ("unavailable", Refusal::Unavailable),
            ("too_many", Refusal::TooMany),
        ] {
            let refused = shown(json!({"kind":"refused","reason":wire}))?;
            assert!(refused == Shown::Refused { reason }, "{wire}");
        }
        Ok(())
    }

    #[test]
    fn a_command_keeps_its_project_and_revision() -> TestResult {
        let [list, open, start] = every_action()?;
        assert!(action(Command::Load) == Ok(list));
        assert!(
            action(Command::Open {
                project_id: project_id()
            }) == Ok(open)
        );
        assert!(
            action(Command::StartEmpty {
                project_id: project_id(),
                expected_revision: 3
            }) == Ok(start)
        );
        for wrong in [String::new(), "x".into(), "b2".repeat(32)] {
            assert!(
                action(Command::Open {
                    project_id: wrong.clone()
                }) == Err(Status::Denied)
            );
            assert!(
                action(Command::StartEmpty {
                    project_id: wrong,
                    expected_revision: 3
                }) == Err(Status::Denied)
            );
        }
        Ok(())
    }

    #[test]
    fn only_a_refused_start_stays_uncertain() -> TestResult {
        let [list, open, start] = every_action()?;
        assert_eq!(failed(Status::Denied, &list), Status::Unsupported);
        assert_eq!(failed(Status::Denied, &open), Status::Unsupported);
        assert_eq!(failed(Status::Denied, &start), Status::Unconfirmed);
        assert_eq!(failed(Status::Revoked, &list), Status::Unavailable);
        assert_eq!(failed(Status::Revoked, &open), Status::RefreshRequired);
        assert_eq!(failed(Status::Revoked, &start), Status::Unconfirmed);
        for status in [
            Status::Busy,
            Status::Unavailable,
            Status::Unsupported,
            Status::Unconfirmed,
        ] {
            for action in [&list, &open, &start] {
                assert_eq!(failed(status, action), status);
            }
        }
        Ok(())
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn projects_are_not_offered_without_a_route() {
    let visit = MobilePersonalUiaVisit {};
    assert!(!available(&visit));
    let page = visit
        .assistant_projects(MobileAssistantProjectsCommand::Load)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.valid_for_millis == 0 && !page.writable);
}
