//! Typed one-request personal assistant channels. These have the same route
//! ownership rules, but never share grants, handshakes or message types.
use super::{
    ConnectCancellation, ConnectFailure, Dialer, LocalNode, OptionalOnionRoute, ValidatedProfile,
    assistant_target, onion_transport_options, route_retired,
};

macro_rules! reviewed_dial {
    ($method:ident, $over:ident, $connection:ident) => {
        pub(in crate::core) async fn $method(
            &self,
            route: &OptionalOnionRoute,
            profile: &ValidatedProfile,
            local: &LocalNode,
            managed_rollover: bool,
            deadline: tokio::time::Instant,
            cancellation: &ConnectCancellation,
        ) -> Result<harw_session_remote::$connection, ConnectFailure> {
            // Use the active visit's transport. Never bind a new network or
            // fall back to the original locator on a managed enrollment.
            #[cfg(all(unix, feature = "android-vpn"))]
            if let Some(managed) = self.managed_for(profile, local) {
                if !managed_rollover {
                    return Err(route_retired());
                }
                return super::managed::on_bound_route(
                    &route.lifetime,
                    cancellation,
                    deadline,
                    managed.owner.$method(deadline, cancellation),
                )
                .await;
            }
            if managed_rollover {
                return Err(route_retired());
            }
            let _ = deadline;
            let target = assistant_target(profile)?;
            let stream = self
                .dial_assistant(route, target.locator, cancellation)
                .await?;
            harw_session_remote::$over(
                stream,
                target,
                local,
                &profile.verifier,
                &onion_transport_options(),
                cancellation,
                route.lifetime.clone(),
            )
            .await
        }
    };
}

impl Dialer {
    reviewed_dial!(
        connect_assistant_inbox,
        connect_assistant_inbox_over,
        AssistantInboxConnection
    );
    reviewed_dial!(
        connect_assistant_permissions,
        connect_assistant_permissions_over,
        AssistantPermissionsConnection
    );
    reviewed_dial!(
        connect_assistant_lifecycle,
        connect_assistant_lifecycle_over,
        AssistantLifecycleConnection
    );
    reviewed_dial!(
        connect_assistant_settings,
        connect_assistant_settings_over,
        AssistantSettingsConnection
    );
    reviewed_dial!(
        connect_assistant_workbench,
        connect_assistant_workbench_over,
        AssistantWorkbenchConnection
    );
    reviewed_dial!(
        connect_assistant_setup,
        connect_assistant_setup_over,
        AssistantSetupConnection
    );
    reviewed_dial!(
        connect_assistant_learning,
        connect_assistant_learning_over,
        AssistantLearningConnection
    );
    reviewed_dial!(
        connect_assistant_scheduling,
        connect_assistant_scheduling_over,
        AssistantSchedulingConnection
    );
    reviewed_dial!(
        connect_assistant_outreach,
        connect_assistant_outreach_over,
        AssistantOutreachConnection
    );
    reviewed_dial!(
        connect_assistant_planning,
        connect_assistant_planning_over,
        AssistantPlanningConnection
    );
    reviewed_dial!(
        connect_assistant_memory,
        connect_assistant_memory_over,
        AssistantMemoryConnection
    );
}

// The client panels of these kinds call their dial from their own modules.
#[allow(dead_code)]
impl Dialer {
    reviewed_dial!(
        connect_assistant_persona_editor,
        connect_assistant_persona_editor_over,
        AssistantPersonaEditorConnection
    );
    reviewed_dial!(
        connect_assistant_learning_control,
        connect_assistant_learning_control_over,
        AssistantLearningControlConnection
    );
    reviewed_dial!(
        connect_assistant_chat_settings,
        connect_assistant_chat_settings_over,
        AssistantChatSettingsConnection
    );
    reviewed_dial!(
        connect_assistant_threads,
        connect_assistant_threads_over,
        AssistantThreadsConnection
    );
    reviewed_dial!(
        connect_assistant_intents,
        connect_assistant_intents_over,
        AssistantIntentsConnection
    );
    reviewed_dial!(
        connect_assistant_capabilities,
        connect_assistant_capabilities_over,
        AssistantCapabilitiesConnection
    );
    reviewed_dial!(
        connect_assistant_provisioning,
        connect_assistant_provisioning_over,
        AssistantProvisioningConnection
    );
    reviewed_dial!(
        connect_assistant_notices,
        connect_assistant_notices_over,
        AssistantNoticesConnection
    );
    reviewed_dial!(
        connect_assistant_approvals,
        connect_assistant_approvals_over,
        AssistantApprovalsConnection
    );
    reviewed_dial!(
        connect_assistant_work_list,
        connect_assistant_work_list_over,
        AssistantWorkListConnection
    );
    reviewed_dial!(
        connect_assistant_work_control,
        connect_assistant_work_control_over,
        AssistantWorkControlConnection
    );
    reviewed_dial!(
        connect_assistant_watches,
        connect_assistant_watches_over,
        AssistantWatchesConnection
    );
    reviewed_dial!(
        connect_assistant_contact,
        connect_assistant_contact_over,
        AssistantContactConnection
    );
    reviewed_dial!(
        connect_assistant_policy,
        connect_assistant_policy_over,
        AssistantPolicyConnection
    );
    reviewed_dial!(
        connect_assistant_devices,
        connect_assistant_devices_over,
        AssistantDevicesConnection
    );
    reviewed_dial!(
        connect_assistant_notebook2,
        connect_assistant_notebook2_over,
        AssistantNotebook2Connection
    );
    reviewed_dial!(
        connect_assistant_automation,
        connect_assistant_automation_over,
        AssistantAutomationConnection
    );
    reviewed_dial!(
        connect_assistant_topics,
        connect_assistant_topics_over,
        AssistantTopicsConnection
    );
    reviewed_dial!(
        connect_assistant_result_decision,
        connect_assistant_result_decision_over,
        AssistantResultDecisionConnection
    );
    reviewed_dial!(
        connect_assistant_cooperation,
        connect_assistant_cooperation_over,
        AssistantCooperationConnection
    );
    reviewed_dial!(
        connect_assistant_defense,
        connect_assistant_defense_over,
        AssistantDefenseConnection
    );
    reviewed_dial!(
        connect_assistant_session_control,
        connect_assistant_session_control_over,
        AssistantSessionControlConnection
    );
    reviewed_dial!(
        connect_assistant_project,
        connect_assistant_project_over,
        AssistantProjectConnection
    );
    reviewed_dial!(
        connect_assistant_conversation_v2,
        connect_assistant_conversation_v2_over,
        AssistantConversationV2Connection
    );
}
