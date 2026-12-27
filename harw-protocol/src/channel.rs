//! Closed transport channel families. Each application endpoint grants its
//! own operations after authenticated admission to the selected family.

use serde::{Deserialize, Serialize};

mod domains;
pub use domains::*;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChannelFamily {
    Client(ClientChannel),
    Internal(InternalChannel),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ClientChannel {
    Control,
    Session,
    SessionQuery,
    Files,
    Attachments,
    Terminal,
    OperatorCommand,
    JobControl,
    JobEvents,
    Dod,
    DodAction,
    Assistant,
    Endpoint,
    Library,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum InternalChannel {
    PeerControl,
    AgentControl,
    AgentMessages,
    AgentEvents,
    AgentHandoff,
    RemoteTools,
    WorkControl,
    Artifacts,
    OwnerCoordination,
}

pub const CLIENT_ONION_SERVICE: &str = "harw-session";
pub const ONION_SERVICE_HEADER: &str = "x-harw-onion-service";
pub const ONION_LOCATOR_GENERATION_HEADER: &str = "x-harw-locator-generation";
pub const ONION_PUBLICATION_GENERATION_HEADER: &str = "x-harw-publication-generation";

pub const CLIENT_FILES_PATH: &str = "/harw/files/v1";
pub const CLIENT_DOD_PATH: &str = "/harw/dod/v1";
pub const CLIENT_FILES_SUBPROTOCOL: &str = "harw.files.v1";
pub const CLIENT_DOD_SUBPROTOCOL: &str = "harw.dod.v1";
pub const CLIENT_ASSISTANT_PATH: &str = "/harw/assistant/v1";
pub const CLIENT_ASSISTANT_SUBPROTOCOL: &str = "harw.assistant.v1";
pub const ASSISTANT_PRESENTATION_FEATURE: &str = "assistant.presentation.v1";
/// Optional picker on a presentation-only Assistant connection.
pub const ASSISTANT_DISCOVERY_FEATURE: &str = "assistant.discovery.v1";
pub const ASSISTANT_HISTORY_FEATURE: &str = "assistant.history.v1";
/// Optional read-only continuation on the same personal history carrier.
pub const ASSISTANT_HISTORY_PART_FEATURE: &str = "assistant.history.part.v1";
/// Exact record timestamps on a history page, negotiated in addition to parts.
pub const ASSISTANT_HISTORY_OBSERVATION_FEATURE: &str = "assistant.history.recorded_at.v1";
pub const ASSISTANT_SUBMIT_FEATURE: &str = "assistant.submit.v1";
pub const ASSISTANT_SUBMIT_STATUS_FEATURE: &str = "assistant.submit-status.v1";
/// Optional stop for the exact running submission of this same connection.
pub const ASSISTANT_SUBMIT_CANCEL_FEATURE: &str = "assistant.submit-cancel.v1";
/// Second conversation version. Each method needs its own negotiated feature.
pub const ASSISTANT_SUBMIT_V2_FEATURE: &str = "assistant.submit.v2";
pub const ASSISTANT_HISTORY_V2_FEATURE: &str = "assistant.history.v2";
pub const ASSISTANT_TURN_LIVE_FEATURE: &str = "assistant.turn-live.v1";
pub const ASSISTANT_ATTACHMENT_PUT_FEATURE: &str = "assistant.attachment.put.v1";
pub const ASSISTANT_ATTACHMENT_READ_FEATURE: &str = "assistant.attachment.read.v1";
pub const ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE: &str = "assistant.attachment.capability.v1";
/// Optional exact digest corroboration of a historical, lookup-only receipt.
pub const ASSISTANT_HISTORICAL_RECEIPT_FEATURE: &str = "assistant.historical-receipt.v1";
/// A dedicated visit for a separately prepared, owner-reviewed read-only occurrence.
pub const ASSISTANT_CYCLE_START_FEATURE: &str = "assistant.cycle-start.v1";
pub const ASSISTANT_ACTIVITY_FEATURE: &str = "assistant.activity-status.v1";
pub const ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE: &str = "assistant.work-driver-activity.v1";
/// A dedicated read of one independently authorized persona revision.
pub const ASSISTANT_PERSONA_REVISION_FEATURE: &str = "assistant.persona-revision.v1";
/// Current effective actions for one exact, independently granted device.
pub const ASSISTANT_INBOX_FEATURE: &str = "assistant.inbox.v1";
pub const ASSISTANT_PERMISSIONS_FEATURE: &str = "assistant.permissions.v1";
/// A separate read of a locally approved, redacted historical setup handoff.
pub const ASSISTANT_SETUP_FEATURE: &str = "assistant.setup.v1";
/// Setup v1 accepts exactly one feature in hello. Offer the optional
/// comparison on that carrier using minor 6 and the original singleton.
/// Only an ACK with this minor and both ordered features enables the field.
/// General Session and other dedicated carriers retain their own minors.
pub const ASSISTANT_SETUP_PROPOSAL_MINOR: u32 = 6;
pub const ASSISTANT_SETUP_PROPOSAL_FEATURE: &str = "assistant.setup.proposal.v1";
/// The shared setup plan on the same carrier. Only an ACK with this minor and
/// all three ordered features enables `include_steps` and `recheck`.
pub const ASSISTANT_SETUP_STEPS_MINOR: u32 = 7;
pub const ASSISTANT_SETUP_STEPS_FEATURE: &str = "assistant.setup.steps.v1";
/// A separate human notebook read or exact revision edit.
pub const ASSISTANT_WORKBENCH_FEATURE: &str = "assistant.workbench.v1";
pub const MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES: usize = 64 * 1024;
/// Single-request human review channels. The shared envelope limit grants
/// no access. Each method requires its own negotiated feature and provider.
pub const MAX_ASSISTANT_REVIEW_MESSAGE_BYTES: usize = MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES;
pub const ASSISTANT_LEARNING_FEATURE: &str = "assistant.learning.v1";
pub const ASSISTANT_MEMORY_FEATURE: &str = "assistant.memory.v1";
/// Memory v1 accepts exactly one feature in hello. The shared spaces and the
/// profile of a conversation are offered on that carrier by this minor with the
/// original single feature; only an acknowledgement with this minor and both
/// ordered features admits them.
pub const ASSISTANT_MEMORY_SPACES_MINOR: u32 = 6;
/// Shared memory of several assistants of one owner, and the memory profile of
/// the current conversation.
pub const ASSISTANT_MEMORY_SPACES_FEATURE: &str = "assistant.memory.spaces.v2";
/// Use of one fact by one model of the asking device, on the same carrier. Only
/// an acknowledgement with this minor and all three ordered features admits it.
pub const ASSISTANT_MEMORY_RELEASE_MINOR: u32 = 7;
pub const ASSISTANT_MEMORY_RELEASE_FEATURE: &str = "assistant.memory.release.v1";
/// Preview, confirm and check an explicit scan for waiting private candidates.
/// The Memory carrier acknowledges it with minor 8 and all four ordered names.
pub const ASSISTANT_MEMORY_RESCAN_MINOR: u32 = 8;
pub const ASSISTANT_MEMORY_RESCAN_FEATURE: &str = "assistant.memory.rescan.v1";
/// Broader, cancellable scans. Acknowledged on the Memory carrier with this
/// minor and all five ordered feature names.
pub const ASSISTANT_MEMORY_BROAD_RESCAN_MINOR: u32 = 9;
pub const ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE: &str = "assistant.memory.rescan.v2";
pub const ASSISTANT_PLANNING_FEATURE: &str = "assistant.planning.v1";
pub const ASSISTANT_OUTREACH_FEATURE: &str = "assistant.outreach.v1";
pub const ASSISTANT_SCHEDULING_FEATURE: &str = "assistant.scheduling.v1";
pub const ASSISTANT_PERSONA_EDITOR_FEATURE: &str = "assistant.persona-editor.v1";
pub const ASSISTANT_LEARNING_CONTROL_FEATURE: &str = "assistant.learning-control.v1";
pub const ASSISTANT_CHAT_SETTINGS_FEATURE: &str = "assistant.chat-settings.v1";
pub const ASSISTANT_THREADS_FEATURE: &str = "assistant.threads.v1";
pub const ASSISTANT_INTENTS_FEATURE: &str = "assistant.intents.v1";
pub const ASSISTANT_CAPABILITIES_FEATURE: &str = "assistant.capabilities.v1";
pub const ASSISTANT_PROVISIONING_FEATURE: &str = "assistant.provisioning.v1";
pub const ASSISTANT_NOTICES_FEATURE: &str = "assistant.notices.v1";
pub const ASSISTANT_APPROVALS_FEATURE: &str = "assistant.approvals.v1";
pub const ASSISTANT_WORK_LIST_FEATURE: &str = "assistant.work.page.v1";
pub const ASSISTANT_WORK_CONTROL_FEATURE: &str = "assistant.work.control.v1";
pub const ASSISTANT_WATCHES_FEATURE: &str = "assistant.watches.v1";
pub const ASSISTANT_CONTACT_FEATURE: &str = "assistant.contact.v1";
pub const ASSISTANT_POLICY_FEATURE: &str = "assistant.policy.v1";
pub const ASSISTANT_DEVICES_FEATURE: &str = "assistant.devices.v1";
pub const ASSISTANT_NOTEBOOK_FEATURE: &str = "assistant.notebook.v1";
pub const ASSISTANT_AUTOMATION_FEATURE: &str = "assistant.automation.v1";
pub const ASSISTANT_TOPICS_FEATURE: &str = "assistant.topics.v1";
pub const ASSISTANT_RESULT_DECISION_FEATURE: &str = "assistant.result-decision.v1";
pub const ASSISTANT_COOPERATION_FEATURE: &str = "assistant.cooperation.v1";
pub const ASSISTANT_DEFENSE_FEATURE: &str = "assistant.defense-assignment.v1";
pub const ASSISTANT_SESSION_CONTROL_FEATURE: &str = "assistant.session-control.v1";
/// Lists and opens the conversations of one assistant in projects with their
/// own memory. Later requests select one by thread ID, so no channel is bound
/// to a project.
pub const ASSISTANT_PROJECT_FEATURE: &str = "assistant.project.v1";
mod review;
pub use review::AssistantReview;
/// Exactly one configuration read or owner-constrained comparison and update.
pub const ASSISTANT_LIFECYCLE_FEATURE: &str = "assistant.lifecycle.v1";
pub const ASSISTANT_SETTINGS_FEATURE: &str = "assistant.settings.v1";
pub const MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES: usize = 8 * 1024;

/// Presentation lookup selects one instance. Owner and tenant come from the
/// authenticated connection and its current grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPresentationRequest {
    pub instance_id: crate::uia::AssistantInstanceId,
}

impl ClientChannel {
    /// Existing session-wire framing on newly isolated, versioned channels.
    #[must_use]
    pub const fn session_wire_route(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Session => Some((
                crate::session_wire::SESSION_WS_PATH,
                crate::session_wire::SESSION_WS_SUBPROTOCOL,
            )),
            Self::Files => Some((CLIENT_FILES_PATH, CLIENT_FILES_SUBPROTOCOL)),
            Self::Dod => Some((CLIENT_DOD_PATH, CLIENT_DOD_SUBPROTOCOL)),
            Self::Assistant => Some((CLIENT_ASSISTANT_PATH, CLIENT_ASSISTANT_SUBPROTOCOL)),
            Self::Endpoint => Some(("/harw/endpoint/v1", "harw.endpoint.v1")),
            _ => self.domain_route(),
        }
    }

    #[must_use]
    pub fn session_method_allowed(self, method: &str) -> bool {
        match self {
            Self::Session => !matches!(
                method,
                crate::methods::METHOD_ASSISTANT_PRESENTATION
                    | crate::methods::METHOD_DOD_OVERVIEW
                    | crate::methods::METHOD_DOD_WAKE
                    | METHOD_ATTACHMENT_READ
                    | METHOD_JOB_EVENTS
                    | METHOD_JOB_TABLE
                    | METHOD_JOB_CONTROL
                    | crate::methods::METHOD_ASSISTANT_DISCOVERY
                    | crate::methods::METHOD_ASSISTANT_HISTORY
                    | crate::methods::METHOD_ASSISTANT_HISTORY_PART
                    | crate::methods::METHOD_ASSISTANT_SUBMIT
                    | crate::methods::METHOD_ASSISTANT_SUBMIT_STATUS
                    | crate::methods::METHOD_ASSISTANT_SUBMIT_CANCEL
                    | crate::methods::METHOD_ASSISTANT_JOB_STATUS
                    | crate::methods::METHOD_ASSISTANT_WORK_DRIVER_STATUS
                    | crate::methods::METHOD_ASSISTANT_PERSONA_REVISION
                    | crate::methods::METHOD_ASSISTANT_INBOX
                    | crate::methods::METHOD_ASSISTANT_PERMISSIONS
                    | crate::methods::METHOD_ASSISTANT_SETUP
                    | crate::methods::METHOD_ASSISTANT_WORKBENCH
                    | crate::methods::METHOD_ASSISTANT_LEARNING
                    | crate::methods::METHOD_ASSISTANT_MEMORY
                    | crate::methods::METHOD_ASSISTANT_PLANNING
                    | crate::methods::METHOD_ASSISTANT_OUTREACH
                    | crate::methods::METHOD_ASSISTANT_SCHEDULING
                    | crate::methods::METHOD_ASSISTANT_SUBMIT_V2
                    | crate::methods::METHOD_ASSISTANT_HISTORY_V2
                    | crate::methods::METHOD_ASSISTANT_TURN_LIVE
                    | crate::methods::METHOD_ASSISTANT_ATTACHMENT_PUT
                    | crate::methods::METHOD_ASSISTANT_ATTACHMENT_READ
                    | crate::methods::METHOD_ASSISTANT_ATTACHMENT_CAPABILITY
                    | crate::methods::METHOD_ASSISTANT_PERSONA_EDITOR
                    | crate::methods::METHOD_ASSISTANT_LEARNING_CONTROL
                    | crate::methods::METHOD_ASSISTANT_CHAT_SETTINGS
                    | crate::methods::METHOD_ASSISTANT_THREADS
                    | crate::methods::METHOD_ASSISTANT_INTENTS
                    | crate::methods::METHOD_ASSISTANT_CAPABILITIES
                    | crate::methods::METHOD_ASSISTANT_PROVISIONING
                    | crate::methods::METHOD_ASSISTANT_NOTICES
                    | crate::methods::METHOD_ASSISTANT_APPROVALS
                    | crate::methods::METHOD_ASSISTANT_WORK_LIST
                    | crate::methods::METHOD_ASSISTANT_WORK_CONTROL
                    | crate::methods::METHOD_ASSISTANT_WATCHES
                    | crate::methods::METHOD_ASSISTANT_CONTACT
                    | crate::methods::METHOD_ASSISTANT_POLICY
                    | crate::methods::METHOD_ASSISTANT_DEVICES
                    | crate::methods::METHOD_ASSISTANT_NOTEBOOK
                    | crate::methods::METHOD_ASSISTANT_AUTOMATION
                    | crate::methods::METHOD_ASSISTANT_TOPICS
                    | crate::methods::METHOD_ASSISTANT_RESULT_DECISION
                    | crate::methods::METHOD_ASSISTANT_COOPERATION
                    | crate::methods::METHOD_ASSISTANT_DEFENSE
                    | crate::methods::METHOD_ASSISTANT_SESSION_CONTROL
                    | crate::methods::METHOD_ASSISTANT_PROJECT
                    | crate::methods::METHOD_ASSISTANT_SETTINGS
                    | crate::methods::METHOD_ASSISTANT_LIFECYCLE
                    | crate::endpoint::METHOD
                    | crate::endpoint::context::METHOD
                    | crate::methods::METHOD_ASSISTANT_CYCLE_PREVIEW
                    | crate::methods::METHOD_ASSISTANT_CYCLE_START
                    | crate::methods::METHOD_CLOUD_FILES_FRAME
            ),
            Self::Files => {
                method == crate::methods::METHOD_SESSION_HELLO || is_files_method(method)
            }
            Self::Dod => matches!(
                method,
                crate::methods::METHOD_SESSION_HELLO
                    | crate::methods::METHOD_DOD_SNAPSHOT
                    | crate::methods::METHOD_DOD_OVERVIEW
                    | crate::methods::METHOD_DOD_WAKE
            ),
            Self::Endpoint => matches!(
                method,
                crate::methods::METHOD_SESSION_HELLO
                    | crate::endpoint::METHOD
                    | crate::endpoint::context::METHOD
            ),
            Self::Assistant => matches!(
                method,
                crate::methods::METHOD_SESSION_HELLO
                    | crate::methods::METHOD_ASSISTANT_PRESENTATION
                    | crate::methods::METHOD_ASSISTANT_DISCOVERY
                    | crate::methods::METHOD_ASSISTANT_HISTORY
                    | crate::methods::METHOD_ASSISTANT_HISTORY_PART
                    | crate::methods::METHOD_ASSISTANT_SUBMIT
                    | crate::methods::METHOD_ASSISTANT_SUBMIT_STATUS
                    | crate::methods::METHOD_ASSISTANT_SUBMIT_CANCEL
                    | crate::methods::METHOD_ASSISTANT_JOB_STATUS
                    | crate::methods::METHOD_ASSISTANT_WORK_DRIVER_STATUS
                    | crate::methods::METHOD_ASSISTANT_PERSONA_REVISION
                    | crate::methods::METHOD_ASSISTANT_INBOX
                    | crate::methods::METHOD_ASSISTANT_PERMISSIONS
                    | crate::methods::METHOD_ASSISTANT_SETUP
                    | crate::methods::METHOD_ASSISTANT_WORKBENCH
                    | crate::methods::METHOD_ASSISTANT_LEARNING
                    | crate::methods::METHOD_ASSISTANT_MEMORY
                    | crate::methods::METHOD_ASSISTANT_PLANNING
                    | crate::methods::METHOD_ASSISTANT_OUTREACH
                    | crate::methods::METHOD_ASSISTANT_SCHEDULING
                    | crate::methods::METHOD_ASSISTANT_SUBMIT_V2
                    | crate::methods::METHOD_ASSISTANT_HISTORY_V2
                    | crate::methods::METHOD_ASSISTANT_TURN_LIVE
                    | crate::methods::METHOD_ASSISTANT_ATTACHMENT_PUT
                    | crate::methods::METHOD_ASSISTANT_ATTACHMENT_READ
                    | crate::methods::METHOD_ASSISTANT_ATTACHMENT_CAPABILITY
                    | crate::methods::METHOD_ASSISTANT_PERSONA_EDITOR
                    | crate::methods::METHOD_ASSISTANT_LEARNING_CONTROL
                    | crate::methods::METHOD_ASSISTANT_CHAT_SETTINGS
                    | crate::methods::METHOD_ASSISTANT_THREADS
                    | crate::methods::METHOD_ASSISTANT_INTENTS
                    | crate::methods::METHOD_ASSISTANT_CAPABILITIES
                    | crate::methods::METHOD_ASSISTANT_PROVISIONING
                    | crate::methods::METHOD_ASSISTANT_NOTICES
                    | crate::methods::METHOD_ASSISTANT_APPROVALS
                    | crate::methods::METHOD_ASSISTANT_WORK_LIST
                    | crate::methods::METHOD_ASSISTANT_WORK_CONTROL
                    | crate::methods::METHOD_ASSISTANT_WATCHES
                    | crate::methods::METHOD_ASSISTANT_CONTACT
                    | crate::methods::METHOD_ASSISTANT_POLICY
                    | crate::methods::METHOD_ASSISTANT_DEVICES
                    | crate::methods::METHOD_ASSISTANT_NOTEBOOK
                    | crate::methods::METHOD_ASSISTANT_AUTOMATION
                    | crate::methods::METHOD_ASSISTANT_TOPICS
                    | crate::methods::METHOD_ASSISTANT_RESULT_DECISION
                    | crate::methods::METHOD_ASSISTANT_COOPERATION
                    | crate::methods::METHOD_ASSISTANT_DEFENSE
                    | crate::methods::METHOD_ASSISTANT_SESSION_CONTROL
                    | crate::methods::METHOD_ASSISTANT_PROJECT
                    | crate::methods::METHOD_ASSISTANT_SETTINGS
                    | crate::methods::METHOD_ASSISTANT_LIFECYCLE
                    | crate::methods::METHOD_ASSISTANT_CYCLE_PREVIEW
                    | crate::methods::METHOD_ASSISTANT_CYCLE_START
            ),
            _ => self.domain_method_allowed(method),
        }
    }
}

/// The application methods exclusive to the dedicated managed Files channel.
#[must_use]
pub fn is_files_method(method: &str) -> bool {
    matches!(
        method,
        crate::methods::METHOD_CLOUD_FILES
            | crate::methods::METHOD_CLOUD_FILE_CHUNK
            | crate::methods::METHOD_CLOUD_FILES_FRAME
    )
}

/// The application methods exclusive to the dedicated managed DoD channel.
#[must_use]
pub fn is_dod_method(method: &str) -> bool {
    matches!(
        method,
        crate::methods::METHOD_DOD_SNAPSHOT
            | crate::methods::METHOD_DOD_OVERVIEW
            | crate::methods::METHOD_DOD_WAKE
            | crate::methods::METHOD_DOD_ASK_ANSWER
            | crate::methods::METHOD_DOD_ASK_RECEIPT
    )
}

pub const INTERNAL_SEALED_CHILD_INFO_PATH: &str = "/harw/agent-internal/v1/child-info";
pub const INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE: &str = "application/vnd.harw.sealed-child-info";
pub const INTERNAL_CHILD_INFO_RECEIPT_PATH: &str = "/harw/agent-internal/v1/child-info/receipt";
pub const INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE: &str =
    "application/vnd.harw.child-info-receipt";
pub const INTERNAL_CHILD_INFO_BROKER_DEPOSIT: &str =
    "/harw/agent-internal/v1/child-info/broker/deposit";
pub const INTERNAL_CHILD_INFO_BROKER_FETCH: &str =
    "/harw/agent-internal/v1/child-info/broker/fetch";
pub const INTERNAL_CHILD_INFO_BROKER_SETTLE: &str =
    "/harw/agent-internal/v1/child-info/broker/settle";
pub const INTERNAL_CHILD_INFO_BROKER_RECEIPT: &str =
    "/harw/agent-internal/v1/child-info/broker/receipt";
pub const INTERNAL_CHILD_INFO_BROKER_CONTENT_TYPE: &str = "application/vnd.harw.child-info-broker";
pub const INTERNAL_CHILD_INFO_BROKER_PROOF_SOURCE_CONTENT_TYPE: &str =
    "application/vnd.harw.child-info-proof-source";
pub const INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES: usize = 32;
pub const INTERNAL_PROBE_PATH: &str = "/harw/agent-internal/v1/probe";
pub const INTERNAL_REMOTE_TOOLS_PATH: &str = "/harw/agent-internal/v1/tools";
pub const INTERNAL_REMOTE_TOOLS_SUBPROTOCOL: &str = "harw.agent-tools.v1";
pub const MAX_INTERNAL_PROBE_RESPONSE: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalProbeReply {
    pub service: String,
    pub locator_generation: u64,
    pub publication_generation: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::*;

    #[test]
    fn assistant_presentation_has_its_own_path_and_closed_method_table() {
        assert_eq!(
            ClientChannel::Assistant.session_wire_route(),
            Some((CLIENT_ASSISTANT_PATH, CLIENT_ASSISTANT_SUBPROTOCOL))
        );
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_SESSION_HELLO));
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_PRESENTATION));
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_DISCOVERY));
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(METHOD_ASSISTANT_DISCOVERY));
        }
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_HISTORY));
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_HISTORY_PART));
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(METHOD_ASSISTANT_HISTORY_PART));
        }
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_SUBMIT));
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_SUBMIT_STATUS));
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_SUBMIT_CANCEL));
        assert!(!ClientChannel::Assistant.session_method_allowed(METHOD_CLOUD_ASSISTANT_CANCEL));
        assert!(ClientChannel::Session.session_method_allowed(METHOD_CLOUD_ASSISTANT_CANCEL));
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_JOB_STATUS));
        for method in [
            METHOD_SESSION_LIST,
            METHOD_TURN_SUBMIT,
            METHOD_DIRECT_OWNER_STATUS,
            METHOD_CLOUD_ASSISTANT_STATUS,
            METHOD_CLOUD_ASSISTANT_SUBMIT,
            METHOD_DOD_SNAPSHOT,
            METHOD_DOD_OVERVIEW,
            METHOD_CLOUD_FILES,
        ] {
            assert!(!ClientChannel::Assistant.session_method_allowed(method));
        }
        assert!(!ClientChannel::Session.session_method_allowed(METHOD_ASSISTANT_PRESENTATION));
        assert!(!ClientChannel::Session.session_method_allowed(METHOD_ASSISTANT_HISTORY));
        assert!(!ClientChannel::Session.session_method_allowed(METHOD_ASSISTANT_SUBMIT));
        assert!(!ClientChannel::Session.session_method_allowed(METHOD_ASSISTANT_SUBMIT_STATUS));
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
            ClientChannel::Endpoint,
        ] {
            assert!(!other.session_method_allowed(METHOD_ASSISTANT_SUBMIT_CANCEL));
        }
        assert!(!ClientChannel::Session.session_method_allowed(METHOD_ASSISTANT_JOB_STATUS));
        assert!(!ClientChannel::Dod.session_method_allowed(METHOD_ASSISTANT_JOB_STATUS));
        assert!(!ClientChannel::Files.session_method_allowed(METHOD_ASSISTANT_JOB_STATUS));
        let instance = serde_json::json!({"instance_id": "assistant-1"});
        assert!(serde_json::from_value::<AssistantPresentationRequest>(instance).is_ok());
        let forged_owner = serde_json::json!({"instance_id": "assistant-1", "owner": "other"});
        assert!(serde_json::from_value::<AssistantPresentationRequest>(forged_owner).is_err());
    }

    #[test]
    fn persona_revision_is_exclusive_to_the_assistant_channel() {
        assert_eq!(
            ASSISTANT_PERSONA_REVISION_FEATURE,
            "assistant.persona-revision.v1"
        );
        assert_eq!(
            METHOD_ASSISTANT_PERSONA_REVISION,
            "assistant.persona-revision.get"
        );
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_PERSONA_REVISION));
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(METHOD_ASSISTANT_PERSONA_REVISION));
        }
    }

    #[test]
    fn second_conversation_version_is_exclusive_to_the_assistant_channel() {
        for (method, feature, name) in [
            (
                METHOD_ASSISTANT_SUBMIT_V2,
                ASSISTANT_SUBMIT_V2_FEATURE,
                "assistant.submit.v2",
            ),
            (
                METHOD_ASSISTANT_HISTORY_V2,
                ASSISTANT_HISTORY_V2_FEATURE,
                "assistant.history.v2",
            ),
            (
                METHOD_ASSISTANT_TURN_LIVE,
                ASSISTANT_TURN_LIVE_FEATURE,
                "assistant.turn-live.v1",
            ),
            (
                METHOD_ASSISTANT_ATTACHMENT_PUT,
                ASSISTANT_ATTACHMENT_PUT_FEATURE,
                "assistant.attachment.put.v1",
            ),
            (
                METHOD_ASSISTANT_ATTACHMENT_READ,
                ASSISTANT_ATTACHMENT_READ_FEATURE,
                "assistant.attachment.read.v1",
            ),
            (
                METHOD_ASSISTANT_ATTACHMENT_CAPABILITY,
                ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE,
                "assistant.attachment.capability.v1",
            ),
        ] {
            assert_eq!(feature, name);
            assert!(ClientChannel::Assistant.session_method_allowed(method));
            for other in [
                ClientChannel::Session,
                ClientChannel::Files,
                ClientChannel::Dod,
                ClientChannel::Endpoint,
            ] {
                assert!(!other.session_method_allowed(method), "{method}");
            }
        }
    }

    #[test]
    fn project_binding_and_project_memory_keep_to_their_channels() {
        assert_eq!(ASSISTANT_PROJECT_FEATURE, "assistant.project.v1");
        assert!(ClientChannel::Assistant.session_method_allowed(METHOD_ASSISTANT_PROJECT));
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
            ClientChannel::Endpoint,
        ] {
            assert!(!other.session_method_allowed(METHOD_ASSISTANT_PROJECT));
        }
        for method in PROJECT_MEMORY_METHODS {
            assert!(ClientChannel::Session.session_method_allowed(method));
            for other in [
                ClientChannel::Assistant,
                ClientChannel::Files,
                ClientChannel::Dod,
                ClientChannel::Endpoint,
                ClientChannel::SessionQuery,
                ClientChannel::JobControl,
            ] {
                assert!(!other.session_method_allowed(method), "{method}");
            }
        }
    }

    #[test]
    fn sealed_files_frames_are_admitted_on_the_files_channel_only() {
        assert!(is_files_method(METHOD_CLOUD_FILES_FRAME));
        assert!(ClientChannel::Files.session_method_allowed(METHOD_CLOUD_FILES_FRAME));
        assert!(ClientChannel::Files.admits_on_visit(METHOD_CLOUD_FILES_FRAME, true));
        assert!(ClientChannel::Files.admits_on_visit(METHOD_CLOUD_FILES_FRAME, false));
        for other in [
            ClientChannel::Control,
            ClientChannel::Session,
            ClientChannel::SessionQuery,
            ClientChannel::Attachments,
            ClientChannel::Terminal,
            ClientChannel::OperatorCommand,
            ClientChannel::JobControl,
            ClientChannel::JobEvents,
            ClientChannel::Dod,
            ClientChannel::DodAction,
            ClientChannel::Assistant,
            ClientChannel::Endpoint,
            ClientChannel::Library,
        ] {
            assert!(!other.session_method_allowed(METHOD_CLOUD_FILES_FRAME));
            assert!(!other.admits_on_visit(METHOD_CLOUD_FILES_FRAME, true));
            assert!(!other.admits_on_visit(METHOD_CLOUD_FILES_FRAME, false));
        }
        // The v1 methods keep their place on an older, unmanaged Session.
        for v1 in [METHOD_CLOUD_FILES, METHOD_CLOUD_FILE_CHUNK] {
            assert!(ClientChannel::Session.session_method_allowed(v1));
            assert!(ClientChannel::Session.admits_on_visit(v1, false));
            assert!(!ClientChannel::Session.admits_on_visit(v1, true));
        }
    }

    #[test]
    fn files_and_dod_cannot_cross_channels_or_own_session_actions() {
        for (channel, permitted) in [
            (ClientChannel::Files, METHOD_CLOUD_FILES),
            (ClientChannel::Dod, METHOD_DOD_SNAPSHOT),
            (ClientChannel::Dod, METHOD_DOD_OVERVIEW),
        ] {
            assert!(channel.session_method_allowed(METHOD_SESSION_HELLO));
            assert!(channel.session_method_allowed(permitted));
            assert!(!channel.session_method_allowed(METHOD_SESSION_CREATE));
            assert!(!channel.session_method_allowed(METHOD_TURN_SUBMIT));
            assert!(!channel.session_method_allowed(METHOD_TOOL_CALL));
            assert!(!channel.session_method_allowed(METHOD_APPROVAL_RESP));
        }
        assert!(!ClientChannel::Files.session_method_allowed(METHOD_DOD_ASK_ANSWER));
        assert!(!ClientChannel::Files.session_method_allowed(METHOD_DOD_ASK_RECEIPT));
        assert!(!ClientChannel::Session.session_method_allowed(METHOD_DOD_OVERVIEW));
        assert!(!ClientChannel::DodAction.session_method_allowed(METHOD_DOD_OVERVIEW));
        assert!(!ClientChannel::Dod.session_method_allowed(METHOD_DOD_ASK_RECEIPT));
        assert!(ClientChannel::DodAction.session_method_allowed(METHOD_DOD_ASK_RECEIPT));
        assert!(!ClientChannel::Dod.session_method_allowed(METHOD_CLOUD_FILE_CHUNK));
        assert!(ClientChannel::Terminal.session_wire_route().is_none());
        assert!(
            ClientChannel::OperatorCommand
                .session_wire_route()
                .is_none()
        );
    }
}
