//! Read-only inventory of human-operated routes. The host checks a fresh
//! grant and negotiates the named feature again for every call. A projection
//! can explain a missing route but never authorize a tool or a submission.

use serde::Serialize;

use super::{
    AssistantAvailability, AssistantCapability, AssistantPermissionsReply,
    AssistantPermissionsRequest, AssistantPresentationSnapshot, UiaProtocolError,
};
use crate::{channel, methods};

/// Required input for a human-operated Assistant route. These are independent
/// of the authority check and are never model-readable tool specifications.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AssistantRouteInput {
    /// The currently selected instance.
    Selection,
    /// A cursor from the current authenticated history connection.
    HistoryCursor,
    /// The newest visible page and its current submission proof.
    LatestPage,
    /// A device-bound status handle for one attempted message.
    SubmitReceipt,
    /// One exact Owner-approved status reference.
    WorkReference,
    /// A confirmed pair from this device and a separately approved cycle.
    ApprovedCycle,
    /// A fresh offer and a separate explicit confirmation.
    ReviewedOffer,
    /// A reviewed menu and exact current configuration and grant revisions.
    ReviewedSetting,
    /// An exact latest visible message after explicit review.
    ReviewedReadPosition,
}

/// Whether the device's current grant allows negotiation of a route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AssistantRouteStatus {
    /// Grant is present. The host still needs to negotiate and admit the input.
    CheckAtUse,
    /// The permissions response does not grant this action.
    NotGranted,
    /// The approved model route is unavailable for new messages.
    ConversationOffline,
}

/// One typed human-operated action. No tool schema, endpoint or grant secret.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub struct AssistantOperatorRoute {
    /// Canonical method identifier.
    pub method: &'static str,
    /// Feature negotiated on the independent visit.
    pub feature: &'static str,
    /// Required permission in addition to the selected instance.
    pub permission: AssistantCapability,
    /// User input required by this visit.
    pub input: AssistantRouteInput,
    /// Point-in-time status, never an authorization token.
    pub status: AssistantRouteStatus,
}

impl AssistantPermissionsReply {
    /// Describe only the registered personal channels, without contacting
    /// the provider, exposing the local host's tool registry or changing state.
    ///
    /// # Errors
    /// Refuses a foreign or stale selected presentation and invalid grants.
    pub fn operator_routes(
        &self,
        view: &AssistantPresentationSnapshot,
    ) -> Result<Vec<AssistantOperatorRoute>, UiaProtocolError> {
        use AssistantCapability::*;
        use AssistantRouteInput::*;
        view.validate()?;
        self.validate_for(&AssistantPermissionsRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
        })?;
        // Cross-check ordinary presentation capabilities where both channels
        // make a claim. Discovery on its own cannot enlarge the grant.
        if [Discover, ReadConversation]
            .iter()
            .any(|cap| self.capabilities.contains(cap) != view.capabilities.contains(cap))
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let route = |method, feature, permission, input| {
            let status = if !self.capabilities.contains(&permission) {
                AssistantRouteStatus::NotGranted
            } else if permission == SendMessage
                && method != methods::METHOD_ASSISTANT_SETUP
                && method != methods::METHOD_ASSISTANT_WORKBENCH
                && channel::AssistantReview::from_method(method).is_none()
                && view.availability != AssistantAvailability::Available
            {
                AssistantRouteStatus::ConversationOffline
            } else {
                AssistantRouteStatus::CheckAtUse
            };
            AssistantOperatorRoute {
                method,
                feature,
                permission,
                input,
                status,
            }
        };
        Ok(vec![
            route(
                methods::METHOD_ASSISTANT_PRESENTATION,
                channel::ASSISTANT_PRESENTATION_FEATURE,
                Discover,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_PERMISSIONS,
                channel::ASSISTANT_PERMISSIONS_FEATURE,
                Discover,
                Selection,
            ),
            // Read-only, with independent owner enrollment. The sender
            // grant is required even if no live model route is configured.
            route(
                methods::METHOD_ASSISTANT_SETUP,
                channel::ASSISTANT_SETUP_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_WORKBENCH,
                channel::ASSISTANT_WORKBENCH_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_LEARNING,
                channel::ASSISTANT_LEARNING_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_MEMORY,
                channel::ASSISTANT_MEMORY_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_PLANNING,
                channel::ASSISTANT_PLANNING_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_OUTREACH,
                channel::ASSISTANT_OUTREACH_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_SCHEDULING,
                channel::ASSISTANT_SCHEDULING_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_PERSONA_EDITOR,
                channel::ASSISTANT_PERSONA_EDITOR_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_LEARNING_CONTROL,
                channel::ASSISTANT_LEARNING_CONTROL_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_CHAT_SETTINGS,
                channel::ASSISTANT_CHAT_SETTINGS_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_THREADS,
                channel::ASSISTANT_THREADS_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_INTENTS,
                channel::ASSISTANT_INTENTS_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_CAPABILITIES,
                channel::ASSISTANT_CAPABILITIES_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_PROVISIONING,
                channel::ASSISTANT_PROVISIONING_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_NOTICES,
                channel::ASSISTANT_NOTICES_FEATURE,
                ReadConversation,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_APPROVALS,
                channel::ASSISTANT_APPROVALS_FEATURE,
                ObserveActivity,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_WORK_LIST,
                channel::ASSISTANT_WORK_LIST_FEATURE,
                ObserveActivity,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_WORK_CONTROL,
                channel::ASSISTANT_WORK_CONTROL_FEATURE,
                ObserveActivity,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_WATCHES,
                channel::ASSISTANT_WATCHES_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_CONTACT,
                channel::ASSISTANT_CONTACT_FEATURE,
                ReadConversation,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_POLICY,
                channel::ASSISTANT_POLICY_FEATURE,
                Configure,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_DEVICES,
                channel::ASSISTANT_DEVICES_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_NOTEBOOK,
                channel::ASSISTANT_NOTEBOOK_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_AUTOMATION,
                channel::ASSISTANT_AUTOMATION_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_TOPICS,
                channel::ASSISTANT_TOPICS_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_RESULT_DECISION,
                channel::ASSISTANT_RESULT_DECISION_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_COOPERATION,
                channel::ASSISTANT_COOPERATION_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_DEFENSE,
                channel::ASSISTANT_DEFENSE_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_SESSION_CONTROL,
                channel::ASSISTANT_SESSION_CONTROL_FEATURE,
                SendMessage,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_PROJECT,
                channel::ASSISTANT_PROJECT_FEATURE,
                ReadConversation,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_HISTORY,
                channel::ASSISTANT_HISTORY_FEATURE,
                ReadConversation,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_HISTORY_PART,
                channel::ASSISTANT_HISTORY_PART_FEATURE,
                ReadConversation,
                HistoryCursor,
            ),
            route(
                methods::METHOD_ASSISTANT_INBOX,
                channel::ASSISTANT_INBOX_FEATURE,
                ReadConversation,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_INBOX,
                channel::ASSISTANT_INBOX_FEATURE,
                ReadConversation,
                ReviewedReadPosition,
            ),
            route(
                methods::METHOD_ASSISTANT_SUBMIT,
                channel::ASSISTANT_SUBMIT_FEATURE,
                SendMessage,
                LatestPage,
            ),
            route(
                methods::METHOD_ASSISTANT_SUBMIT_STATUS,
                channel::ASSISTANT_SUBMIT_STATUS_FEATURE,
                ReadConversation,
                SubmitReceipt,
            ),
            route(
                methods::METHOD_ASSISTANT_SUBMIT_CANCEL,
                channel::ASSISTANT_SUBMIT_CANCEL_FEATURE,
                SendMessage,
                SubmitReceipt,
            ),
            route(
                methods::METHOD_ASSISTANT_JOB_STATUS,
                channel::ASSISTANT_ACTIVITY_FEATURE,
                ObserveActivity,
                WorkReference,
            ),
            route(
                methods::METHOD_ASSISTANT_WORK_DRIVER_STATUS,
                channel::ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE,
                ObserveActivity,
                WorkReference,
            ),
            route(
                methods::METHOD_ASSISTANT_CYCLE_PREVIEW,
                channel::ASSISTANT_CYCLE_START_FEATURE,
                DelegateTasks,
                ApprovedCycle,
            ),
            route(
                methods::METHOD_ASSISTANT_CYCLE_START,
                channel::ASSISTANT_CYCLE_START_FEATURE,
                DelegateTasks,
                ReviewedOffer,
            ),
            route(
                methods::METHOD_ASSISTANT_PERSONA_REVISION,
                channel::ASSISTANT_PERSONA_REVISION_FEATURE,
                ReadPersonaRevision,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_SETTINGS,
                channel::ASSISTANT_SETTINGS_FEATURE,
                Configure,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_SETTINGS,
                channel::ASSISTANT_SETTINGS_FEATURE,
                Configure,
                ReviewedSetting,
            ),
            route(
                methods::METHOD_ASSISTANT_LIFECYCLE,
                channel::ASSISTANT_LIFECYCLE_FEATURE,
                ManageLifecycle,
                Selection,
            ),
            route(
                methods::METHOD_ASSISTANT_LIFECYCLE,
                channel::ASSISTANT_LIFECYCLE_FEATURE,
                ManageLifecycle,
                ReviewedSetting,
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::num::NonZeroU64;

    #[test]
    fn read_admission_never_projects_tools_or_task_authority()
    -> Result<(), Box<dyn std::error::Error>> {
        use AssistantCapability::*;
        let view: AssistantPresentationSnapshot = serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "display_name":"Example", "availability":"offline",
            "last_verified_unix":1,"capabilities":["discover","read_conversation"]
        }))?;
        let mut grant = AssistantPermissionsReply {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision: NonZeroU64::MIN,
            checked_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: jiff::Timestamp::MAX,
            capabilities: vec![Discover, ReadConversation],
        };
        let routes = grant.operator_routes(&view)?;
        assert!(routes.iter().all(|route| match route.permission {
            Discover | ReadConversation => route.status == AssistantRouteStatus::CheckAtUse,
            _ => route.status == AssistantRouteStatus::NotGranted,
        }));
        assert!(routes.iter().any(|route| {
            route.method == methods::METHOD_ASSISTANT_SUBMIT_CANCEL
                && route.permission == SendMessage
                && route.status == AssistantRouteStatus::NotGranted
        }));
        for kind in channel::AssistantReview::ALL {
            let mut found = routes.iter().filter(|route| route.method == kind.method());
            let route = found.next().ok_or("missing route")?;
            assert!(found.next().is_none(), "{}", kind.method());
            assert_eq!(route.feature, kind.feature());
        }
        for (method, status) in [
            (
                methods::METHOD_ASSISTANT_NOTICES,
                AssistantRouteStatus::CheckAtUse,
            ),
            (
                methods::METHOD_ASSISTANT_PROJECT,
                AssistantRouteStatus::CheckAtUse,
            ),
            (
                methods::METHOD_ASSISTANT_DEVICES,
                AssistantRouteStatus::NotGranted,
            ),
            (
                methods::METHOD_ASSISTANT_POLICY,
                AssistantRouteStatus::NotGranted,
            ),
        ] {
            assert!(
                routes
                    .iter()
                    .any(|route| route.method == method && route.status == status)
            );
        }
        grant.capabilities.push(ObserveActivity);
        assert!(
            grant
                .operator_routes(&view)?
                .iter()
                .any(|route| route.permission == ObserveActivity
                    && route.status == AssistantRouteStatus::CheckAtUse)
        );
        grant.capabilities.push(SendMessage);
        assert!(grant.operator_routes(&view)?.iter().any(|route| {
            route.method == methods::METHOD_ASSISTANT_SETUP
                && route.status == AssistantRouteStatus::CheckAtUse
        }));
        assert!(
            grant
                .operator_routes(&view)?
                .iter()
                .any(|route| route.status == AssistantRouteStatus::ConversationOffline)
        );
        grant.capabilities.push(CancelTasks);
        assert!(grant.operator_routes(&view).is_err());
        grant.capabilities.pop();
        grant.config_revision = NonZeroU64::MIN;
        assert!(grant.operator_routes(&view).is_err());
        Ok(())
    }
}
