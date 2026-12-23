//! Which tools the server reports for this assistant, and why one is missing.
//! Read only: a row grants nothing and promises nothing, because each call is
//! still admitted on its own. A tool that nobody could check stays apart from
//! one that is missing.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;

#[cfg(feature = "onion")]
use {
    super::super::valid_interval,
    harw_protocol::uia::{
        AssistantCapabilitiesAction, AssistantCapabilitiesRequest, AssistantCapabilitiesResult,
        AssistantCapability, AssistantCapabilitySurface, AssistantPermissionsRequest,
        AssistantToolAccess, AssistantToolRow, AssistantToolUnavailable,
    },
    harw_types::ContentDigest,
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

/// Where the assistant would use the tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantToolSurface {
    Conversation,
    Work,
}

/// This app's own reading of a tool name, for display only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantToolGroup {
    Files,
    Commands,
    System,
    Git,
    Notes,
    Web,
    Hosts,
    Sessions,
    Work,
    Proposals,
    Assistants,
    /// Also every name this app does not know.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantToolReason {
    WorkSessionUnavailable,
    ExecutionScopeUnavailable,
    TurnDoesNotAllowTools,
    /// Also an unknown tool. The host does not tell them apart.
    ToolNotAdmitted,
    OperatorCommandNotAdmitted,
    NodeUnreachable,
    FeatureNotOffered,
    NotConfigured,
    NotGranted,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantToolAccess {
    /// Reported as available, never a promise that a call will work.
    Direct,
    /// Only a helper with one of these roles can use the tool.
    Delegated { roles: Vec<String> },
    /// Only a human can use it.
    OperatorOnly,
    Missing {
        reason: MobileAssistantToolReason,
        node: Option<String>,
        feature: Option<String>,
    },
    /// Nobody could ask, so the tool may exist or not.
    NotChecked {
        reason: MobileAssistantToolReason,
        node: Option<String>,
        feature: Option<String>,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantToolRow {
    pub name: String,
    pub group: MobileAssistantToolGroup,
    pub access: MobileAssistantToolAccess,
    /// Whether the terminal version has this tool built in. `None` = the host
    /// made no comparison.
    pub baseline: Option<bool>,
}

/// The comparison with the built-in tools of the terminal version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantToolCoverage {
    pub compared: u16,
    /// `None` = unknown, never zero.
    pub available: Option<u16>,
}

/// Selects the next page of exactly this list and grants nothing.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantToolsNext {
    pub offset: u16,
    pub inventory: String,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantToolsResult {
    View {
        surface: MobileAssistantToolSurface,
        rows: Vec<MobileAssistantToolRow>,
        next: Option<MobileAssistantToolsNext>,
        /// `None` = the host made no comparison.
        coverage: Option<MobileAssistantToolCoverage>,
    },
    /// The list changed since its first page. Start again without `next`.
    Changed,
}

/// One answer. Without the status `Ready` the result is empty, which says
/// nothing about any tool.
#[derive(uniffi::Record)]
pub struct MobileAssistantToolsPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileAssistantToolsResult>,
}

impl MobileAssistantToolsPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            result: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// One page of the tools the server reports now. It changes nothing and
    /// can be repeated.
    pub async fn assistant_tool_inventory(
        &self,
        surface: MobileAssistantToolSurface,
        next: Option<MobileAssistantToolsNext>,
    ) -> MobileAssistantToolsPage {
        #[cfg(feature = "onion")]
        {
            self.read_tools(surface, next)
                .await
                .unwrap_or_else(MobileAssistantToolsPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (surface, next);
            MobileAssistantToolsPage::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
fn action(
    surface: MobileAssistantToolSurface,
    next: Option<MobileAssistantToolsNext>,
) -> Result<AssistantCapabilitiesAction, Status> {
    let (offset, inventory) = match next {
        None => (0, None),
        Some(next) => {
            let inventory = next
                .inventory
                .parse::<ContentDigest>()
                .map_err(|_| Status::Denied)?;
            (next.offset, Some(inventory))
        }
    };
    Ok(AssistantCapabilitiesAction::Inspect {
        surface: match surface {
            MobileAssistantToolSurface::Conversation => AssistantCapabilitySurface::Conversation,
            MobileAssistantToolSurface::Work => AssistantCapabilitySurface::Work,
        },
        offset,
        inventory,
    })
}

/// What a failed exchange means. The rights were read just before, so a denial
/// means that the host does not have the function. This host answers every
/// refusal with `Revoked`, which must not end the visit.
#[cfg(feature = "onion")]
fn refused(status: Status) -> Status {
    match status {
        Status::Denied => Status::Unsupported,
        Status::Revoked => Status::Unavailable,
        status => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The current grant and the time it allows.
    async fn tools_grant(&self, started: Instant) -> Result<(NonZeroU64, Instant), Status> {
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

    /// Reads one page with a grant read for exactly this call.
    async fn read_tools(
        &self,
        surface: MobileAssistantToolSurface,
        next: Option<MobileAssistantToolsNext>,
    ) -> Result<MobileAssistantToolsPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let action = action(surface, next)?;
        let (grant_revision, until) = self.tools_grant(started).await?;
        let request = AssistantCapabilitiesRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let reply = self
            .exchange_capabilities(request, (false, Some(until)))
            .await
            .map_err(refused)?;
        let valid = valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS);
        if Instant::now() >= started + Duration::from_millis(valid) || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        Ok(MobileAssistantToolsPage {
            status: Status::Ready,
            valid_for_millis: valid,
            result: Some(reply.result.into()),
        })
    }
}

/// The reasons that say only that nobody could ask. The tool may exist.
#[cfg(feature = "onion")]
fn unchecked(reason: AssistantToolUnavailable) -> bool {
    use AssistantToolUnavailable as Reason;
    match reason {
        Reason::WorkSessionUnavailable
        | Reason::ExecutionScopeUnavailable
        | Reason::NodeUnreachable => true,
        Reason::TurnDoesNotAllowTools
        | Reason::ToolNotAdmitted
        | Reason::OperatorCommandNotAdmitted
        | Reason::FeatureNotOffered
        | Reason::NotConfigured
        | Reason::NotGranted => false,
    }
}

/// An unknown name stays visible in `Other`.
#[cfg(feature = "onion")]
fn group(name: &str) -> MobileAssistantToolGroup {
    use MobileAssistantToolGroup as Group;
    match name {
        "list_sessions"
        | "read_session"
        | "session_state"
        | "session_approvals"
        | "prepare_session_instruction"
        | "prepare_session_stop"
        | "investigate_session" => Group::Sessions,
        "work_status" | "start_work" => Group::Work,
        "propose_change" | "show_persona" => Group::Proposals,
        "read_web_page" | "search_web" => Group::Web,
        _ if name.starts_with("peer_") => Group::Assistants,
        _ => match name.split_once('.').map(|(family, _)| family) {
            Some("fs" | "fsread" | "explore" | "doc") => Group::Files,
            Some("shell" | "job" | "process" | "cargo" | "container" | "tunnel") => Group::Commands,
            Some("sys") => Group::System,
            Some("git") => Group::Git,
            Some("obsidian") => Group::Notes,
            Some("web" | "browser") => Group::Web,
            Some("hosts") => Group::Hosts,
            Some("work_driver") => Group::Work,
            _ => Group::Other,
        },
    }
}

#[cfg(feature = "onion")]
impl From<AssistantToolUnavailable> for MobileAssistantToolReason {
    fn from(reason: AssistantToolUnavailable) -> Self {
        use AssistantToolUnavailable as Reason;
        match reason {
            Reason::WorkSessionUnavailable => Self::WorkSessionUnavailable,
            Reason::ExecutionScopeUnavailable => Self::ExecutionScopeUnavailable,
            Reason::TurnDoesNotAllowTools => Self::TurnDoesNotAllowTools,
            Reason::ToolNotAdmitted => Self::ToolNotAdmitted,
            Reason::OperatorCommandNotAdmitted => Self::OperatorCommandNotAdmitted,
            Reason::NodeUnreachable => Self::NodeUnreachable,
            Reason::FeatureNotOffered => Self::FeatureNotOffered,
            Reason::NotConfigured => Self::NotConfigured,
            Reason::NotGranted => Self::NotGranted,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantToolAccess> for MobileAssistantToolAccess {
    fn from(access: AssistantToolAccess) -> Self {
        match access {
            AssistantToolAccess::Direct {} => Self::Direct,
            AssistantToolAccess::Delegated { roles } => Self::Delegated { roles },
            AssistantToolAccess::OperatorOnly { .. } => Self::OperatorOnly,
            AssistantToolAccess::Unavailable {
                reason,
                node,
                feature,
            } => {
                let node = node.map(|node| node.to_string());
                if unchecked(reason) {
                    Self::NotChecked {
                        reason: reason.into(),
                        node,
                        feature,
                    }
                } else {
                    Self::Missing {
                        reason: reason.into(),
                        node,
                        feature,
                    }
                }
            }
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantToolRow> for MobileAssistantToolRow {
    fn from(row: AssistantToolRow) -> Self {
        Self {
            group: group(&row.name),
            name: row.name,
            access: row.access.into(),
            baseline: row.baseline,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantCapabilitiesResult> for MobileAssistantToolsResult {
    fn from(result: AssistantCapabilitiesResult) -> Self {
        match result {
            AssistantCapabilitiesResult::View {
                surface,
                rows,
                next_offset,
                inventory,
                parity,
            } => {
                let rows: Vec<MobileAssistantToolRow> = rows.into_iter().map(Into::into).collect();
                // The host counts a tool it could not check as not available.
                let counted = !rows
                    .iter()
                    .any(|row| matches!(row.access, MobileAssistantToolAccess::NotChecked { .. }));
                Self::View {
                    surface: match surface {
                        AssistantCapabilitySurface::Conversation => {
                            MobileAssistantToolSurface::Conversation
                        }
                        AssistantCapabilitySurface::Work => MobileAssistantToolSurface::Work,
                    },
                    rows,
                    next: next_offset.map(|offset| MobileAssistantToolsNext {
                        offset,
                        inventory: inventory.to_string(),
                    }),
                    coverage: parity.map(|parity| MobileAssistantToolCoverage {
                        compared: parity.baseline,
                        available: counted.then_some(parity.available),
                    }),
                }
            }
            AssistantCapabilitiesResult::Changed {} => Self::Changed,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use MobileAssistantToolAccess as Access;
    use MobileAssistantToolReason as Reason;
    use MobileAssistantToolSurface as Surface;
    use MobileAssistantToolsResult as Shown;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn shown_access(access: Value) -> Result<Access, serde_json::Error> {
        Ok(serde_json::from_value::<AssistantToolAccess>(access)?.into())
    }

    fn shown(result: Value) -> Result<Shown, serde_json::Error> {
        Ok(serde_json::from_value::<AssistantCapabilitiesResult>(result)?.into())
    }

    fn digest() -> String {
        "a1".repeat(32)
    }

    /// One baseline tool that is not available for this reason.
    fn compared(reason: &str) -> Value {
        json!({"kind":"view","surface":"work","inventory":digest(),
               "rows":[{"name":"fs.read","access":{"kind":"unavailable","reason":reason},
                        "baseline":true}],
               "parity":{"baseline":2,"available":0}})
    }

    #[test]
    fn every_reason_keeps_its_meaning_and_only_three_mean_not_checked() -> TestResult {
        for (wire, reason, open) in [
            (
                "work_session_unavailable",
                Reason::WorkSessionUnavailable,
                true,
            ),
            (
                "execution_scope_unavailable",
                Reason::ExecutionScopeUnavailable,
                true,
            ),
            ("node_unreachable", Reason::NodeUnreachable, true),
            (
                "turn_does_not_allow_tools",
                Reason::TurnDoesNotAllowTools,
                false,
            ),
            ("tool_not_admitted", Reason::ToolNotAdmitted, false),
            (
                "operator_command_not_admitted",
                Reason::OperatorCommandNotAdmitted,
                false,
            ),
            ("feature_not_offered", Reason::FeatureNotOffered, false),
            ("not_configured", Reason::NotConfigured, false),
            ("not_granted", Reason::NotGranted, false),
        ] {
            let (node, feature) = (None, None);
            let expected = if open {
                Access::NotChecked {
                    reason,
                    node,
                    feature,
                }
            } else {
                Access::Missing {
                    reason,
                    node,
                    feature,
                }
            };
            let access = shown_access(json!({"kind":"unavailable","reason":wire}))?;
            assert!(access == expected, "{wire}");
        }
        Ok(())
    }

    #[test]
    fn every_access_keeps_its_roles_and_targets() -> TestResult {
        assert!(shown_access(json!({"kind":"direct"}))? == Access::Direct);
        assert!(
            shown_access(json!({"kind":"delegated","roles":["worker","reviewer"]}))?
                == Access::Delegated {
                    roles: vec!["worker".into(), "reviewer".into()]
                }
        );
        assert!(
            shown_access(json!({"kind":"operator_only","permission":"owner"}))?
                == Access::OperatorOnly
        );
        let target = |reason: &str| {
            shown_access(json!({"kind":"unavailable","reason":reason,
                                "node":"node-2","feature":"assistant.x.v1"}))
        };
        assert!(
            target("feature_not_offered")?
                == Access::Missing {
                    reason: Reason::FeatureNotOffered,
                    node: Some("node-2".into()),
                    feature: Some("assistant.x.v1".into()),
                }
        );
        assert!(
            target("node_unreachable")?
                == Access::NotChecked {
                    reason: Reason::NodeUnreachable,
                    node: Some("node-2".into()),
                    feature: Some("assistant.x.v1".into()),
                }
        );
        Ok(())
    }

    #[test]
    fn a_count_without_a_check_is_unknown_and_never_zero() -> TestResult {
        for (reason, available) in [
            ("work_session_unavailable", None),
            ("turn_does_not_allow_tools", Some(0)),
        ] {
            let Shown::View { coverage, rows, .. } = shown(compared(reason))? else {
                return Err("view missing".into());
            };
            assert_eq!(
                coverage,
                Some(MobileAssistantToolCoverage {
                    compared: 2,
                    available
                })
            );
            assert!(rows.len() == 1 && rows[0].baseline == Some(true));
        }
        let plain = json!({"kind":"view","surface":"conversation","inventory":digest(),
                           "rows":[{"name":"work_status","access":{"kind":"direct"}}]});
        let Shown::View {
            surface,
            rows,
            next,
            coverage,
        } = shown(plain)?
        else {
            return Err("view missing".into());
        };
        assert!(surface == Surface::Conversation && next.is_none() && coverage.is_none());
        assert!(rows.len() == 1 && rows[0].baseline.is_none());
        assert!(rows[0].name == "work_status" && rows[0].group == MobileAssistantToolGroup::Work);
        Ok(())
    }

    #[test]
    fn the_next_page_selects_exactly_the_same_list() -> TestResult {
        let mut first = compared("work_session_unavailable");
        first["next_offset"] = json!(1);
        let Shown::View {
            surface,
            next: Some(next),
            ..
        } = shown(first)?
        else {
            return Err("next page missing".into());
        };
        assert!(next.offset == 1 && next.inventory == digest());
        let wanted: AssistantCapabilitiesAction = serde_json::from_value(
            json!({"kind":"inspect","surface":"work","offset":1,"inventory":digest()}),
        )?;
        assert!(action(surface, Some(next)) == Ok(wanted));

        let start: AssistantCapabilitiesAction =
            serde_json::from_value(json!({"kind":"inspect","surface":"conversation","offset":0}))?;
        assert!(action(Surface::Conversation, None) == Ok(start));
        for wrong in [String::new(), "a1".into(), "zz".repeat(32)] {
            let next = MobileAssistantToolsNext {
                offset: 1,
                inventory: wrong,
            };
            assert!(action(Surface::Work, Some(next)) == Err(Status::Denied));
        }
        assert!(shown(json!({"kind":"changed"}))? == Shown::Changed);
        Ok(())
    }

    #[test]
    fn a_name_has_one_group_and_an_unknown_name_is_not_hidden() {
        use MobileAssistantToolGroup as Group;
        for (name, expected) in [
            ("fs.read", Group::Files),
            ("shell.exec", Group::Commands),
            ("sys.ps", Group::System),
            ("git.status", Group::Git),
            ("obsidian.read", Group::Notes),
            ("web.fetch", Group::Web),
            ("read_web_page", Group::Web),
            ("search_web", Group::Web),
            ("hosts.write", Group::Hosts),
            ("list_sessions", Group::Sessions),
            ("work_status", Group::Work),
            ("work_driver.stop", Group::Work),
            ("show_persona", Group::Proposals),
            ("peer_review_0123456789ab", Group::Assistants),
            ("read_file", Group::Other),
            ("fs", Group::Other),
            ("new.tool", Group::Other),
        ] {
            assert_eq!(group(name), expected, "{name}");
        }
    }

    #[test]
    fn a_refused_list_never_ends_the_visit() {
        assert_eq!(refused(Status::Denied), Status::Unsupported);
        assert_eq!(refused(Status::Revoked), Status::Unavailable);
        for status in [
            Status::Ready,
            Status::Applied,
            Status::Unsupported,
            Status::Busy,
            Status::Unavailable,
            Status::RefreshRequired,
            Status::Unconfirmed,
        ] {
            assert_eq!(refused(status), status);
        }
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn tools_are_not_offered_without_a_route() {
    let visit = MobilePersonalUiaVisit {};
    assert!(!available(&visit));
    let page = visit
        .assistant_tool_inventory(MobileAssistantToolSurface::Conversation, None)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.valid_for_millis == 0);
}
