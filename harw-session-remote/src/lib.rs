//! `harw-session-remote`: the session control plane client (W00 §2.5).
//!
//! Connects to a host over a local Unix socket or an own-cloud
//! `harw-node-transport` channel, upgrades to `harw.session.v1`, performs
//! `session.hello`, multiplexes request correlation and implements
//! [`harw_protocol::SessionPort`] so a TUI or `harw attach` cannot tell the
//! transports apart (W00 D1). No provider credential or host secret lives
//! here.
//!
//! Client core (S06) is implemented: connect, upgrade, hello, request
//! correlation, frame routing and [`RemotePort`]. Reconnect and the alias
//! store (S07) are still skeleton stubs. File ownership (see
//! `W00-ws-integration-map.md`):
//! - [`conn`] (S06): endpoints, connect, hello, correlation.
//! - [`port`] (S06): the `SessionPort` implementation.
//! - [`reconnect`] (S07): backoff with jitter, resume cursors.
//! - [`alias`] (S07): machine-local host alias store.

#![forbid(unsafe_code)]

pub mod alias;
#[cfg(feature = "onion-files")]
mod assistant_activity;
#[cfg(feature = "onion-files")]
mod assistant_conversation;
#[cfg(feature = "onion-files")]
mod assistant_cycle_start;
#[cfg(feature = "onion-files")]
mod assistant_history;
#[cfg(feature = "onion-files")]
mod assistant_inbox;
#[cfg(feature = "onion-files")]
mod assistant_live;
#[cfg(feature = "onion-files")]
mod assistant_persona_revision;
#[cfg(feature = "onion-files")]
pub use assistant_inbox::AssistantInboxConnection;
#[cfg(feature = "onion-files")]
mod assistant_permissions;
#[cfg(feature = "onion-files")]
pub use assistant_permissions::AssistantPermissionsConnection;
#[cfg(feature = "onion-files")]
mod assistant_setup;
#[cfg(feature = "onion-files")]
pub use assistant_setup::AssistantSetupConnection;
#[cfg(feature = "onion-files")]
mod assistant_workbench;
#[cfg(feature = "onion-files")]
pub use assistant_workbench::AssistantWorkbenchConnection;
#[cfg(feature = "onion-files")]
mod assistant_review;
#[cfg(feature = "onion-files")]
pub use assistant_review::{
    AssistantApprovalsConnection, AssistantAutomationConnection, AssistantCapabilitiesConnection,
    AssistantChatSettingsConnection, AssistantContactConnection, AssistantCooperationConnection,
    AssistantDefenseConnection, AssistantDevicesConnection, AssistantIntentsConnection,
    AssistantLearningConnection, AssistantLearningControlConnection, AssistantMemoryConnection,
    AssistantMemoryExtensions, AssistantNotebook2Connection, AssistantNoticesConnection,
    AssistantOutreachConnection, AssistantPersonaEditorConnection, AssistantPlanningConnection,
    AssistantPolicyConnection, AssistantProjectConnection, AssistantProvisioningConnection,
    AssistantResultDecisionConnection, AssistantSchedulingConnection,
    AssistantSessionControlConnection, AssistantThreadsConnection, AssistantTopicsConnection,
    AssistantWatchesConnection, AssistantWorkControlConnection, AssistantWorkListConnection,
};
#[cfg(feature = "onion-files")]
mod assistant_lifecycle;
#[cfg(feature = "onion-files")]
mod assistant_settings;
#[cfg(feature = "onion-files")]
mod endpoint;
#[cfg(feature = "onion-files")]
pub use endpoint::{EndpointConnection, SessionContextConnection};
#[cfg(feature = "onion")]
pub mod agent_tools;
#[cfg(feature = "onion-files")]
mod assistant_presentation;
#[cfg(feature = "onion-files")]
mod assistant_submit_receipt;
pub mod channel_manager;
pub mod conn;
mod connector;
#[cfg(feature = "endpoint-credentials")]
pub mod endpoint_credentials;
#[cfg(feature = "operator-command")]
pub mod operator_command;
mod owner_status;
pub mod port;
mod profile;
pub mod reconnect;
#[cfg(feature = "onion")]
pub mod rollover;
#[cfg(feature = "terminal")]
pub mod terminal;

#[cfg(feature = "onion")]
mod workspace_agent_tools;
pub use alias::{AliasStore, HostAlias};
#[cfg(feature = "onion-files")]
pub use assistant_activity::{AssistantActivityConnection, AssistantWorkDriverConnection};
#[cfg(feature = "onion-files")]
pub use assistant_conversation::{
    AssistantAttachmentConnection, AssistantConversationConnection,
    AssistantConversationObservation, AssistantConversationPage,
    AssistantConversationPageWithParts, AssistantConversationV2Connection,
    AssistantConversationV2Page, AssistantHistoryV2Cursor, AssistantHistoryV2Part,
    AssistantHistoryV2PartCursor, AssistantRecordedFile, AssistantSubmissionError,
    AssistantSubmitIntent, AssistantSubmitOutcome, AssistantSubmitStop, AssistantSubmitV2Intent,
    AssistantTurnOptions, AssistantUpload, AssistantUploadFile, AssistantUploadStep,
    MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};
#[cfg(feature = "onion-files")]
pub use assistant_cycle_start::AssistantCycleStartConnection;
#[cfg(feature = "onion-files")]
pub use assistant_history::{
    AssistantHistoryConnection, AssistantHistoryCursor, AssistantHistoryMessage,
    AssistantHistoryObservation, AssistantHistoryPage, AssistantHistoryPageWithParts,
    AssistantHistoryPart, AssistantHistoryPartCursor, AssistantHistoryRole,
};
#[cfg(feature = "onion-files")]
pub use assistant_lifecycle::AssistantLifecycleConnection;
#[cfg(feature = "onion-files")]
pub use assistant_live::{
    AssistantLiveConnection, AssistantLiveCursor, AssistantLiveProgress, AssistantLiveQueue,
};
#[cfg(feature = "onion-files")]
pub use assistant_persona_revision::AssistantPersonaRevisionConnection;
#[cfg(feature = "onion-files")]
pub use assistant_presentation::AssistantPresentationConnection;
#[cfg(feature = "onion-files")]
pub use assistant_settings::AssistantSettingsConnection;
#[cfg(feature = "onion-files")]
pub use assistant_submit_receipt::{
    AssistantReceiptRecoveryScope, AssistantSubmitReceiptHandle, AssistantSubmitStatus,
    AssistantSubmitStatusConnection,
};
pub use conn::ChannelLiveness;
#[cfg(feature = "onion-files")]
#[doc(hidden)]
pub use conn::wake::GuardedWakeRequest;
pub use conn::{
    ConnectOptions, Endpoint, NodeEndpoint, RemoteConnection, RemoteFrames, connect_io,
    connect_node, connect_unix,
};
#[cfg(feature = "onion-files")]
pub use conn::{connect_node_files_channel_over, connect_node_onion_over};
#[cfg(feature = "operator-command")]
pub use connector::connect_operator_command_over;
#[cfg(feature = "terminal")]
pub use connector::connect_terminal_over;
#[cfg(feature = "onion-files")]
pub use connector::domain_isolation;
#[cfg(feature = "onion")]
pub use connector::rollover::{HandoverSource, ManagedOnionRollover};
#[cfg(all(feature = "onion-vpn", unix))]
pub use connector::rollover::{PlatformOnionNetwork, PlatformRolloverCarrier};
pub use connector::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectStage, DirectConnector,
    RoutePolicy, connect_pinned_direct,
};
#[cfg(feature = "onion-files")]
pub use connector::{
    IsolatedOnionChannel, PinnedOnionPublication, connect_assistant_activity_over,
    connect_assistant_approvals_over, connect_assistant_attachments_over,
    connect_assistant_automation_over, connect_assistant_capabilities_over,
    connect_assistant_chat_settings_over, connect_assistant_contact_over,
    connect_assistant_conversation_over, connect_assistant_conversation_v2_over,
    connect_assistant_cooperation_over, connect_assistant_cycle_start_over,
    connect_assistant_defense_over, connect_assistant_devices_over, connect_assistant_history_over,
    connect_assistant_inbox_over, connect_assistant_intents_over,
    connect_assistant_learning_control_over, connect_assistant_learning_over,
    connect_assistant_lifecycle_over, connect_assistant_live_over, connect_assistant_memory_over,
    connect_assistant_notebook2_over, connect_assistant_notices_over,
    connect_assistant_outreach_over, connect_assistant_permissions_over,
    connect_assistant_persona_editor_over, connect_assistant_persona_revision_over,
    connect_assistant_planning_over, connect_assistant_policy_over,
    connect_assistant_presentation_over, connect_assistant_project_over,
    connect_assistant_provisioning_over, connect_assistant_result_decision_over,
    connect_assistant_scheduling_over, connect_assistant_session_control_over,
    connect_assistant_settings_over, connect_assistant_setup_over,
    connect_assistant_submit_status_over, connect_assistant_threads_over,
    connect_assistant_topics_over, connect_assistant_watches_over,
    connect_assistant_work_control_over, connect_assistant_work_driver_over,
    connect_assistant_work_list_over, connect_assistant_workbench_over, connect_endpoint_over,
    connect_onion_channel_over,
};
#[cfg(feature = "onion")]
pub use connector::{
    OnionConnectBudgets, OnionConnector, agent_tool_isolation, connect_agent_tools,
    connect_agent_tools_over,
};
#[cfg(feature = "onion")]
pub use harw_onion::OnionClientConfig;
pub use harw_onion::OnionLocator;
pub use owner_status::{
    FencedOwnerStatusLink, OwnerStatusDevice, OwnerStatusHubLink, ReservedOwnerStatus,
};
pub use port::RemotePort;
pub use profile::{ConnectionProfile, OwnerStatusHubProfile, ProfileError};
pub use reconnect::{BackoffPolicy, ResumeCursors};
#[cfg(feature = "onion")]
pub use workspace_agent_tools::{AgentToolConnection, AgentToolTarget};

use harw_protocol::PortError;

/// Failures of the session client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RemoteError {
    /// Skeleton stub: the named entry point is not implemented yet.
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
    /// Connecting or upgrading failed.
    #[error("connect: {0}")]
    Connect(String),
    /// The peer on the selected Onion connection did not prove its pinned identity.
    #[error("source identity could not be verified")]
    SourceIdentity,
    /// The host violated the protocol.
    #[error("protocol: {0}")]
    Protocol(String),
    /// A local alias/state file could not be read or written.
    #[error("state: {0}")]
    State(String),
}

impl From<RemoteError> for PortError {
    fn from(error: RemoteError) -> Self {
        match error {
            RemoteError::Protocol(detail) => Self::Protocol(detail),
            other => Self::Transport(other.to_string()),
        }
    }
}

#[cfg(feature = "onion")]
pub mod internal;
#[cfg(feature = "onion")]
pub mod internal_probe;
