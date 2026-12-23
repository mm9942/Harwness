//! One visit per call to a separately authorized kind of the personal
//! Assistant. All kinds share these rules. The coordinator still checks every
//! grant, and a server that does not offer a kind refuses its connection.
//! Teams have their own module, and the tool inventory has one for its paging.

use std::num::NonZeroU64;

use harw_types::NodeId;

/// Whether the reviewed confirmation of a request has expired. A kind marked
/// `read_only` has no confirmation with a time limit.
macro_rules! review_expired {
    (reviewed, $request:ident, $action:ident) => {
        matches!(&$request.action,
            harw_protocol::uia::$action::Apply { review_until, .. }
                if jiff::Timestamp::now() >= *review_until
        )
    };
    // The topics of this kind have a reviewed confirmation of their own.
    (reviewed_topics, $request:ident, $action:ident) => {
        matches!(&$request.action,
            harw_protocol::uia::$action::Apply { review_until, .. }
            | harw_protocol::uia::$action::ApplyTopics { review_until, .. }
                if jiff::Timestamp::now() >= *review_until
        )
    };
    (read_only, $request:ident, $action:ident) => {
        false
    };
}
pub(super) use review_expired;

/// The pair of calls for one kind. The fields in brackets are the additional
/// request fields of that kind, in the order of the arguments.
macro_rules! review_call {
    (
        $(#[$doc:meta])*
        $mode:ident $name:ident, $if_current:ident, $connect:ident,
        $request:ident, $action:ident, $reply:ident,
        [$($field:ident: $kind:ty),*]
    ) => {
        impl $crate::AssistantPresentationClient {
            $(#[$doc])*
            ///
            /// An uncertain change requires a new read. Never replay it
            /// automatically.
            ///
            /// # Errors
            /// Refuses older peers, stale epochs, changed grants and foreign
            /// selections.
            pub async fn $name(
                &self,
                selection: &$crate::PersonalUiaSelection,
                grant_revision: std::num::NonZeroU64,
                $($field: $kind,)*
                action: harw_protocol::uia::$action,
            ) -> $crate::Result<harw_protocol::uia::$reply> {
                self.$if_current(selection, grant_revision, $($field,)* action, || true)
                    .await
            }

            #[doc = concat!("Like [`Self::", stringify!($name), "`], but recheck the caller's")]
            /// review deadline, session and selection after negotiation,
            /// immediately before dispatching the one request.
            ///
            /// # Errors
            /// A rejected local preflight closes this visit without sending the
            /// operation. All normal validation and transport errors apply.
            pub async fn $if_current(
                &self,
                selection: &$crate::PersonalUiaSelection,
                grant_revision: std::num::NonZeroU64,
                $($field: $kind,)*
                action: harw_protocol::uia::$action,
                current: impl FnOnce() -> bool,
            ) -> $crate::Result<harw_protocol::uia::$reply> {
                use $crate::{RemoteCallErrorKind, RemoteConnectError, SdkError};

                let view = selection
                    .presentation()
                    .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
                self.validate_target(&view.instance)?;
                let request = harw_protocol::uia::$request {
                    instance: view.instance.clone(),
                    definition: view.definition.clone(),
                    config_revision: view.config_revision,
                    grant_revision,
                    $($field,)*
                    action,
                };
                request.validate().map_err(|_| {
                    SdkError::invalid(
                        "assistant",
                        concat!("invalid ", stringify!($name), " request"),
                    )
                })?;
                let cancellation = harw_session_remote::ConnectCancellation::new();
                let _stop = cancellation.clone().drop_guard();
                let channel = match &self.managed {
                    Some(owner) => {
                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(240);
                        Box::pin(owner.$connect(deadline, &cancellation))
                            .await
                            .map_err(SdkError::from_rollover)?
                    }
                    None => {
                        let connector = self.context.onion_connector().await?;
                        Box::pin(connector.$connect(&self.profile.0, &cancellation))
                            .await
                            .map_err(RemoteConnectError::from_remote)?
                    }
                };
                if channel.coordinator_epoch() != request.instance.coordinator.epoch.get() {
                    return Err(SdkError::RemoteCall(
                        RemoteCallErrorKind::AssistantCoordinatorChanged,
                    ));
                }
                if !current()
                    || $crate::assistant_presentation::reviews::review_expired!(
                        $mode, request, $action
                    )
                {
                    return Err(SdkError::invalid(
                        "assistant",
                        concat!(stringify!($name), " review expired"),
                    ));
                }
                channel
                    .$name(request, &cancellation)
                    .await
                    .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
            }
        }
    };
}
pub(super) use review_call;

review_call!(
    /// Show, export or edit the persona of the selected assistant. Start with a
    /// read and confirm exactly the previewed change.
    reviewed persona_editor, persona_editor_if_current, connect_assistant_persona_editor,
    AssistantPersonaEditorRequest, AssistantPersonaEditorAction, AssistantPersonaEditorReply,
    []
);
review_call!(
    /// Read or change what the assistant may learn. Rows describe the stored
    /// state only and grant nothing.
    reviewed learning_control, learning_control_if_current, connect_assistant_learning_control,
    AssistantLearningControlRequest, AssistantLearningControlAction, AssistantLearningControlReply,
    []
);
review_call!(
    /// Read or change the settings of the personal chat. No action grants a
    /// disclosure or raises a budget.
    reviewed chat_settings, chat_settings_if_current, connect_assistant_chat_settings,
    AssistantChatSettingsRequest, AssistantChatSettingsAction, AssistantChatSettingsReply,
    []
);
review_call!(
    /// List, select or change the named conversations of the assistant. A thread
    /// ID is a selection and never a grant.
    reviewed threads, threads_if_current, connect_assistant_threads,
    AssistantThreadsRequest, AssistantThreadsAction, AssistantThreadsReply,
    []
);
review_call!(
    /// Read or decide proposals taken from ordinary messages. A proposal has no
    /// effect before its reviewed confirmation.
    reviewed intents, intents_if_current, connect_assistant_intents,
    AssistantIntentsRequest, AssistantIntentsAction, AssistantIntentsReply,
    []
);
review_call!(
    /// Create, retire or migrate one assistant. Obtain the provisioning revision
    /// with the first inspection and keep it through preview and confirmation.
    reviewed provisioning, provisioning_if_current, connect_assistant_provisioning,
    AssistantProvisioningRequest, AssistantProvisioningAction, AssistantProvisioningReply,
    [provisioning_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or acknowledge durable notices. Keep the sharing revision of the first
    /// page for all further pages.
    read_only notices, notices_if_current, connect_assistant_notices,
    AssistantNoticesRequest, AssistantNoticesAction, AssistantNoticesReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or answer what the background work of this assistant waits for.
    read_only approvals, approvals_if_current, connect_assistant_approvals,
    AssistantApprovalsRequest, AssistantApprovalsAction, AssistantApprovalsReply,
    []
);
review_call!(
    /// Read the work of this assistant. Rows that are not provably bound to it are
    /// not counted.
    read_only work_list, work_list_if_current, connect_assistant_work_list,
    AssistantWorkListRequest, AssistantWorkListAction, AssistantWorkListReply,
    []
);
review_call!(
    /// Admit, stop or steer one job of this assistant. Each right is granted
    /// separately.
    reviewed work_control, work_control_if_current, connect_assistant_work_control,
    AssistantWorkControlRequest, AssistantWorkControlAction, AssistantWorkControlReply,
    []
);
review_call!(
    /// Read or change the read-only watches of this assistant. Keep the sharing
    /// revision of the first page.
    reviewed watches, watches_if_current, connect_assistant_watches,
    AssistantWatchesRequest, AssistantWatchesAction, AssistantWatchesReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or change when the assistant may contact its owner. Keep the sharing
    /// revision of the first view.
    reviewed_topics contact, contact_if_current, connect_assistant_contact,
    AssistantContactRequest, AssistantContactAction, AssistantContactReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or narrow background policy, budgets and retention. Keep the sharing
    /// revision of the first view.
    reviewed policy, policy_if_current, connect_assistant_policy,
    AssistantPolicyRequest, AssistantPolicyAction, AssistantPolicyReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// List the devices that may use this assistant, or revoke a grant.
    read_only devices, devices_if_current, connect_assistant_devices,
    AssistantDevicesRequest, AssistantDevicesAction, AssistantDevicesReply,
    []
);
review_call!(
    /// Read or change complete personal notes. Keep the sharing revision of the
    /// first page.
    reviewed notebook2, notebook2_if_current, connect_assistant_notebook2,
    AssistantNotebook2Request, AssistantNotebook2Action, AssistantNotebook2Reply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or change reminders, standing checks and their run history. Keep the
    /// sharing revision of the first page.
    reviewed automation, automation_if_current, connect_assistant_automation,
    AssistantAutomationRequest, AssistantAutomationAction, AssistantAutomationReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or change research topics. Saving text neither settles a hypothesis nor
    /// starts a run.
    reviewed topics, topics_if_current, connect_assistant_topics,
    AssistantTopicsRequest, AssistantTopicsAction, AssistantTopicsReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Record the owner's decision on one exact verified result. A decision merges,
    /// publishes and reruns nothing.
    reviewed result_decision, result_decision_if_current, connect_assistant_result_decision,
    AssistantResultDecisionRequest, AssistantResultDecisionAction, AssistantResultDecisionReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Read or change the terms under which this assistant accompanies security
    /// findings.
    reviewed defense, defense_if_current, connect_assistant_defense,
    AssistantDefenseRequest, AssistantDefenseAction, AssistantDefenseReply,
    [sharing_revision: Option<NonZeroU64>]
);
review_call!(
    /// Observe or control sessions on one target node. Naming a node proves no
    /// access to it.
    reviewed session_control, session_control_if_current, connect_assistant_session_control,
    AssistantSessionRequest, AssistantSessionAction, AssistantSessionReply,
    [sharing_revision: Option<NonZeroU64>, node: NodeId]
);
review_call!(
    /// List the projects with their own memory, open the conversation of one,
    /// or start it empty after its memory was deleted.
    read_only project, project_if_current, connect_assistant_project,
    AssistantProjectRequest, AssistantProjectAction, AssistantProjectReply,
    []
);

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{AssistantPersonaChange, AssistantPersonaEditorAction};
    use jiff::{SignedDuration, Timestamp};

    struct Call {
        action: AssistantPersonaEditorAction,
    }

    /// Only the time limit of a confirmation can expire on the client.
    #[test]
    fn an_expired_confirmation_is_found_before_the_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let request = Call {
            action: AssistantPersonaEditorAction::Show {},
        };
        assert!(!review_expired!(
            reviewed,
            request,
            AssistantPersonaEditorAction
        ));
        let now = Timestamp::now();
        for (review_until, expired) in [
            (now.checked_sub(SignedDuration::from_secs(1))?, true),
            (now.checked_add(SignedDuration::from_secs(60))?, false),
        ] {
            let request = Call {
                action: AssistantPersonaEditorAction::Apply {
                    expected: 2,
                    change: AssistantPersonaChange::Restore { revision: 1 },
                    review: "review-1".into(),
                    review_until,
                    request_id: "request-1".into(),
                    share_name: false,
                },
            };
            assert_eq!(
                review_expired!(reviewed, request, AssistantPersonaEditorAction),
                expired
            );
        }
        Ok(())
    }
}
