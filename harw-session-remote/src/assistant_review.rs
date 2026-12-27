//! A single human review per connection. Each topic has a separate typed API,
//! an exclusive mandatory feature, and a response bound to the exact request.

use std::sync::Mutex;

use harw_protocol::{
    PortError,
    channel::{AssistantReview, MAX_ASSISTANT_REVIEW_MESSAGE_BYTES},
    uia::{
        AssistantApprovalsReply, AssistantApprovalsRequest, AssistantAutomationReply,
        AssistantAutomationRequest, AssistantCapabilitiesReply, AssistantCapabilitiesRequest,
        AssistantChatSettingsReply, AssistantChatSettingsRequest, AssistantContactReply,
        AssistantContactRequest, AssistantCooperationReply, AssistantCooperationRequest,
        AssistantDefenseReply, AssistantDefenseRequest, AssistantDevicesReply,
        AssistantDevicesRequest, AssistantIntentsReply, AssistantIntentsRequest,
        AssistantLearningControlReply, AssistantLearningControlRequest, AssistantLearningReply,
        AssistantLearningRequest, AssistantMemoryReply, AssistantMemoryRequest,
        AssistantNotebook2Reply, AssistantNotebook2Request, AssistantNoticesReply,
        AssistantNoticesRequest, AssistantOutreachReply, AssistantOutreachRequest,
        AssistantPersonaEditorReply, AssistantPersonaEditorRequest, AssistantPlanningReply,
        AssistantPlanningRequest, AssistantPolicyReply, AssistantPolicyRequest,
        AssistantProjectReply, AssistantProjectRequest, AssistantProvisioningReply,
        AssistantProvisioningRequest, AssistantResultDecisionReply, AssistantResultDecisionRequest,
        AssistantSchedulingReply, AssistantSchedulingRequest, AssistantSessionReply,
        AssistantSessionRequest, AssistantThreadsReply, AssistantThreadsRequest,
        AssistantTopicsReply, AssistantTopicsRequest, AssistantWatchesReply,
        AssistantWatchesRequest, AssistantWorkControlReply, AssistantWorkControlRequest,
        AssistantWorkListReply, AssistantWorkListRequest,
    },
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

macro_rules! review_connection {
    ($name:ident, $kind:ident, $op:ident, $request:ty, $reply:ty $(, $feature:ident, $extended:ident)*) => {
        /// An authenticated visit for one explicitly reviewed personal operation.
        pub struct $name {
            epoch: u64,
            channel: Mutex<Option<AssistantPresentationConnection>>,
        }

        impl $name {
            pub(crate) fn connect_options() -> ConnectOptions {
                let mut options = assistant_presentation::read_connect_options(
                    concat!("Harwness Assistant ", stringify!($op)),
                    AssistantReview::$kind.feature(),
                    MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
                );
                options.requested_caps = Some(crate::assistant_conversation::SUBMIT_CAPS);
                $(options
                    .features
                    .push(harw_protocol::channel::$feature.to_owned());)*
                options
            }

            pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
                Self {
                    epoch: channel.coordinator_epoch(),
                    channel: Mutex::new(Some(channel)),
                }
            }

            /// Coordinator epoch verified by this pinned connection.
            #[must_use]
            pub fn coordinator_epoch(&self) -> u64 {
                self.epoch
            }

            /// Send the exact reviewed request once, even on a lost response.
            ///
            /// # Errors
            /// Refuses reused, cancelled or stale visits and mismatched responses.
            pub async fn $op(
                &self,
                request: $request,
                cancellation: &ConnectCancellation,
            ) -> Result<$reply, PortError> {
                let channel = self
                    .channel
                    .lock()
                    .map_err(|_| PortError::Transport("review visit unavailable".into()))?
                    .take()
                    .ok_or_else(|| PortError::Denied("review visit already used".into()))?;
                request
                    .validate()
                    .map_err(|error| PortError::Protocol(error.to_string()))?;
                $(
                    // Nothing of the extension leaves for a host that did not
                    // acknowledge it.
                    if request.action.$extended()
                        && !channel.has_feature(harw_protocol::channel::$feature)
                    {
                        return Err(PortError::Denied(
                            "assistant memory extension unavailable".into(),
                        ));
                    }
                )*
                let reply: $reply = channel
                    .call_assistant(
                        &request.instance,
                        AssistantReview::$kind.method(),
                        &request,
                        cancellation,
                    )
                    .await?;
                reply
                    .validate_for(&request)
                    .map_err(|error| PortError::Protocol(error.to_string()))?;
                channel.require_live()?;
                Ok(reply)
            }
        }
    };
}

review_connection!(
    AssistantLearningConnection,
    Learning,
    learning,
    AssistantLearningRequest,
    AssistantLearningReply
);
review_connection!(
    AssistantMemoryConnection,
    Memory,
    memory,
    AssistantMemoryRequest,
    AssistantMemoryReply,
    ASSISTANT_MEMORY_SPACES_FEATURE,
    requires_spaces_v2,
    ASSISTANT_MEMORY_RELEASE_FEATURE,
    requires_release,
    ASSISTANT_MEMORY_RESCAN_FEATURE,
    requires_rescan,
    ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE,
    requires_broad_rescan
);

/// What the host of one memory visit acknowledged beyond the first version.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AssistantMemoryExtensions {
    /// Shared spaces and the profile of a conversation.
    pub spaces: bool,
    /// Use of one fact by a model on this device.
    pub release: bool,
    /// Preview, confirm and check an explicit scan for waiting private candidates.
    pub rescan: bool,
    /// A broader scan with progress and cancellation.
    pub broad_rescan: bool,
}

impl AssistantMemoryConnection {
    /// Whether this exact connection acknowledged the shared spaces and with
    /// them the profile of a conversation. Read it before the single request,
    /// a used visit reports false.
    #[must_use]
    pub fn shared_spaces(&self) -> bool {
        self.extensions().spaces
    }

    /// Everything this exact connection acknowledged. Read it before the single
    /// request, a used visit reports nothing.
    #[must_use]
    pub fn extensions(&self) -> AssistantMemoryExtensions {
        let Ok(channel) = self.channel.lock() else {
            return AssistantMemoryExtensions::default();
        };
        let knows = |feature| {
            channel
                .as_ref()
                .is_some_and(|channel| channel.has_feature(feature))
        };
        AssistantMemoryExtensions {
            spaces: knows(harw_protocol::channel::ASSISTANT_MEMORY_SPACES_FEATURE),
            release: knows(harw_protocol::channel::ASSISTANT_MEMORY_RELEASE_FEATURE),
            rescan: knows(harw_protocol::channel::ASSISTANT_MEMORY_RESCAN_FEATURE),
            broad_rescan: knows(harw_protocol::channel::ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE),
        }
    }
}

review_connection!(
    AssistantPlanningConnection,
    Planning,
    planning,
    AssistantPlanningRequest,
    AssistantPlanningReply
);
review_connection!(
    AssistantOutreachConnection,
    Outreach,
    outreach,
    AssistantOutreachRequest,
    AssistantOutreachReply
);
review_connection!(
    AssistantSchedulingConnection,
    Scheduling,
    scheduling,
    AssistantSchedulingRequest,
    AssistantSchedulingReply
);
review_connection!(
    AssistantPersonaEditorConnection,
    PersonaEditor,
    persona_editor,
    AssistantPersonaEditorRequest,
    AssistantPersonaEditorReply
);
review_connection!(
    AssistantLearningControlConnection,
    LearningControl,
    learning_control,
    AssistantLearningControlRequest,
    AssistantLearningControlReply
);
review_connection!(
    AssistantChatSettingsConnection,
    ChatSettings,
    chat_settings,
    AssistantChatSettingsRequest,
    AssistantChatSettingsReply
);
review_connection!(
    AssistantThreadsConnection,
    Threads,
    threads,
    AssistantThreadsRequest,
    AssistantThreadsReply
);
review_connection!(
    AssistantIntentsConnection,
    Intents,
    intents,
    AssistantIntentsRequest,
    AssistantIntentsReply
);
review_connection!(
    AssistantCapabilitiesConnection,
    Capabilities,
    capabilities,
    AssistantCapabilitiesRequest,
    AssistantCapabilitiesReply
);
review_connection!(
    AssistantProvisioningConnection,
    Provisioning,
    provisioning,
    AssistantProvisioningRequest,
    AssistantProvisioningReply
);
review_connection!(
    AssistantNoticesConnection,
    Notices,
    notices,
    AssistantNoticesRequest,
    AssistantNoticesReply
);
review_connection!(
    AssistantApprovalsConnection,
    Approvals,
    approvals,
    AssistantApprovalsRequest,
    AssistantApprovalsReply
);
review_connection!(
    AssistantWorkListConnection,
    WorkList,
    work_list,
    AssistantWorkListRequest,
    AssistantWorkListReply
);
review_connection!(
    AssistantWorkControlConnection,
    WorkControl,
    work_control,
    AssistantWorkControlRequest,
    AssistantWorkControlReply
);
review_connection!(
    AssistantWatchesConnection,
    Watches,
    watches,
    AssistantWatchesRequest,
    AssistantWatchesReply
);
review_connection!(
    AssistantContactConnection,
    Contact,
    contact,
    AssistantContactRequest,
    AssistantContactReply
);
review_connection!(
    AssistantPolicyConnection,
    Policy,
    policy,
    AssistantPolicyRequest,
    AssistantPolicyReply
);
review_connection!(
    AssistantDevicesConnection,
    Devices,
    devices,
    AssistantDevicesRequest,
    AssistantDevicesReply
);
review_connection!(
    AssistantNotebook2Connection,
    Notebook2,
    notebook2,
    AssistantNotebook2Request,
    AssistantNotebook2Reply
);
review_connection!(
    AssistantAutomationConnection,
    Automation,
    automation,
    AssistantAutomationRequest,
    AssistantAutomationReply
);
review_connection!(
    AssistantTopicsConnection,
    Topics,
    topics,
    AssistantTopicsRequest,
    AssistantTopicsReply
);
review_connection!(
    AssistantResultDecisionConnection,
    ResultDecision,
    result_decision,
    AssistantResultDecisionRequest,
    AssistantResultDecisionReply
);
review_connection!(
    AssistantCooperationConnection,
    Cooperation,
    cooperation,
    AssistantCooperationRequest,
    AssistantCooperationReply
);
review_connection!(
    AssistantDefenseConnection,
    Defense,
    defense,
    AssistantDefenseRequest,
    AssistantDefenseReply
);
review_connection!(
    AssistantSessionControlConnection,
    SessionControl,
    session_control,
    AssistantSessionRequest,
    AssistantSessionReply
);
review_connection!(
    AssistantProjectConnection,
    Project,
    project,
    AssistantProjectRequest,
    AssistantProjectReply
);

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::{
        channel::{
            ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE, ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
            ASSISTANT_MEMORY_FEATURE, ASSISTANT_MEMORY_RELEASE_FEATURE,
            ASSISTANT_MEMORY_RELEASE_MINOR, ASSISTANT_MEMORY_RESCAN_FEATURE,
            ASSISTANT_MEMORY_RESCAN_MINOR, ASSISTANT_MEMORY_SPACES_FEATURE,
            ASSISTANT_MEMORY_SPACES_MINOR,
        },
        methods::{METHOD_ASSISTANT_MEMORY, METHOD_SESSION_HELLO},
        session_wire::{ClientCaps, HelloAck, HelloParams, SESSION_WIRE_MINOR},
        uia::{
            AssistantMemoryAccess, AssistantMemoryAction, AssistantMemoryProfileAction,
            AssistantMemoryResult, AssistantMemorySource, AssistantSharedMemoryAction,
            AssistantSharedMemoryResult,
        },
    };
    use harw_session_ws::{
        Role, WebSocketStream,
        codec::{Inbound, decode, encode_response, ok_response},
    };
    use serde_json::json;
    use tokio::io::DuplexStream;

    use super::*;
    use crate::{
        ChannelLiveness, assistant_conversation::SUBMIT_CAPS, assistant_presentation::negotiated,
        assistant_submit_receipt::AssistantReceiptSource,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn memory_ack(minor: u32, features: &[&str]) -> HelloAck {
        HelloAck {
            wire_minor: minor,
            features: features.iter().map(|name| (*name).to_owned()).collect(),
            host_epoch: 5,
            granted: SUBMIT_CAPS,
        }
    }

    fn memory_request(action: AssistantMemoryAction) -> TestResult<AssistantMemoryRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "gateway", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "first" },
                "coordinator": { "node": "gateway", "key_fingerprint": vec![1; 32], "epoch": 5 }
            },
            "definition": { "id": "fixture", "revision": 3, "digest": "ab".repeat(32) },
            "config_revision": 7,
            "grant_revision": 4,
            "sharing_revision": null,
            "action": action,
        }))?)
    }

    fn memory_reply(
        request: &AssistantMemoryRequest,
        result: AssistantMemoryResult,
    ) -> TestResult<AssistantMemoryReply> {
        Ok(AssistantMemoryReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: std::num::NonZeroU64::MIN,
            checked_at: "2026-01-01T00:00:00Z".parse()?,
            expires_at: "2026-01-01T00:01:00Z".parse()?,
            access: AssistantMemoryAccess::default(),
            writable: false,
            partial: false,
            result,
        })
    }

    /// Answer one hello and return the peer side together with the visit.
    async fn memory_visit(
        granted: &HelloAck,
        cancel: &ConnectCancellation,
    ) -> TestResult<(WebSocketStream<DuplexStream>, AssistantMemoryConnection)> {
        let options = AssistantMemoryConnection::connect_options();
        let host = memory_request(AssistantMemoryAction::Overview)?
            .instance
            .coordinator;
        let (a, b) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let handshake = async {
            let frame = server.next().await.ok_or("no hello")??;
            let Inbound::Request(req) = decode(frame, &options.limits)? else {
                return Err("expected hello".into());
            };
            assert_eq!(req.method, METHOD_SESSION_HELLO);
            let hello: HelloParams = serde_json::from_value(req.params)?;
            // An old host sees its own single name. Only the minor differs.
            assert_eq!(hello.features, [ASSISTANT_MEMORY_FEATURE]);
            assert_eq!(hello.wire_minor, ASSISTANT_MEMORY_BROAD_RESCAN_MINOR);
            assert_eq!(hello.requested_caps, Some(SUBMIT_CAPS));
            server
                .send(encode_response(&ok_response(req.id, json!(granted)))?)
                .await?;
            TestResult::Ok(())
        };
        let (sent, remote) = tokio::join!(
            handshake,
            crate::conn::start_with_liveness(
                client,
                &options,
                Some(host.node.clone()),
                false,
                Some(ChannelLiveness::new(cancel.clone(), None)),
            )
        );
        sent?;
        let lane = AssistantPresentationConnection::new(
            remote?,
            host.node.clone(),
            host.key_fingerprint,
            AssistantReceiptSource::fixture(),
        );
        Ok((server, AssistantMemoryConnection::new(lane)))
    }

    #[test]
    fn shared_spaces_need_their_minor_and_both_names_in_order() {
        let (base, extra) = (ASSISTANT_MEMORY_FEATURE, ASSISTANT_MEMORY_SPACES_FEATURE);
        let minor = ASSISTANT_MEMORY_SPACES_MINOR;
        let offered = AssistantMemoryConnection::connect_options();
        assert!(negotiated(&memory_ack(minor, &[base, extra]), &offered));
        assert!(negotiated(
            &memory_ack(
                ASSISTANT_MEMORY_RELEASE_MINOR,
                &[base, extra, ASSISTANT_MEMORY_RELEASE_FEATURE]
            ),
            &offered
        ));
        // A host without the extension stays a valid v1 visit.
        for minor in [1, SESSION_WIRE_MINOR, minor] {
            assert!(negotiated(&memory_ack(minor, &[base]), &offered));
        }
        for refused in [
            memory_ack(SESSION_WIRE_MINOR, &[base, extra]),
            memory_ack(minor, &[extra, base]),
            memory_ack(minor, &[extra]),
            memory_ack(minor + 1, &[base, extra]),
            memory_ack(ASSISTANT_MEMORY_BROAD_RESCAN_MINOR + 1, &[base]),
            memory_ack(minor, &[base, extra, ASSISTANT_MEMORY_RELEASE_FEATURE]),
            memory_ack(0, &[base]),
        ] {
            assert!(!negotiated(&refused, &offered));
        }
        let mut passive = memory_ack(minor, &[base, extra]);
        passive.granted = ClientCaps::OBSERVE;
        assert!(!negotiated(&passive, &offered));
        assert!(!negotiated(
            &memory_ack(minor, &[base, extra]),
            &AssistantLearningConnection::connect_options()
        ));
    }

    #[test]
    fn a_rescan_acknowledges_its_minor_and_all_four_names_in_order() {
        let offered = AssistantMemoryConnection::connect_options();
        let (base, spaces, release, rescan) = (
            ASSISTANT_MEMORY_FEATURE,
            ASSISTANT_MEMORY_SPACES_FEATURE,
            ASSISTANT_MEMORY_RELEASE_FEATURE,
            ASSISTANT_MEMORY_RESCAN_FEATURE,
        );
        let minor = ASSISTANT_MEMORY_RESCAN_MINOR;
        let names = [base, spaces, release, rescan];
        assert!(negotiated(&memory_ack(minor, &names), &offered));
        for refused in [
            memory_ack(ASSISTANT_MEMORY_RELEASE_MINOR, &names),
            memory_ack(minor, &[base, spaces, rescan, release]),
            memory_ack(minor, &[base, spaces, rescan]),
            memory_ack(minor, &[base, release, rescan]),
            memory_ack(minor, &[base, spaces, release]),
        ] {
            assert!(!negotiated(&refused, &offered));
        }
    }

    #[test]
    fn the_broader_rescan_needs_its_own_minor_and_fifth_name() {
        let options = AssistantMemoryConnection::connect_options();
        let legacy = [
            ASSISTANT_MEMORY_FEATURE,
            ASSISTANT_MEMORY_SPACES_FEATURE,
            ASSISTANT_MEMORY_RELEASE_FEATURE,
            ASSISTANT_MEMORY_RESCAN_FEATURE,
        ];
        let [base, spaces, release, rescan] = legacy;
        let broad = ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE;
        let names = [base, spaces, release, rescan, broad];
        let minor = ASSISTANT_MEMORY_BROAD_RESCAN_MINOR;
        assert!(negotiated(&memory_ack(minor, &names), &options));
        assert!(negotiated(
            &memory_ack(ASSISTANT_MEMORY_RESCAN_MINOR, &legacy),
            &options
        ));
        for refused in [
            memory_ack(minor, &legacy),
            memory_ack(minor, &[base, spaces, release, broad]),
            memory_ack(minor, &[base, spaces, release, broad, rescan]),
            memory_ack(ASSISTANT_MEMORY_RESCAN_MINOR, &names),
        ] {
            assert!(!negotiated(&refused, &options));
        }
    }

    #[tokio::test]
    async fn shared_memory_is_never_sent_without_its_acknowledgement() -> TestResult {
        let cancel = ConnectCancellation::new();
        let limits = AssistantMemoryConnection::connect_options().limits;
        let plain = memory_ack(SESSION_WIRE_MINOR, &[ASSISTANT_MEMORY_FEATURE]);
        let overview = memory_request(AssistantMemoryAction::Overview)?;
        for extended in [
            AssistantMemoryAction::Shared {
                action: AssistantSharedMemoryAction::Spaces,
            },
            AssistantMemoryAction::Profile {
                action: AssistantMemoryProfileAction::Inspect,
            },
        ] {
            let (mut server, connection) = memory_visit(&plain, &cancel).await?;
            assert!(!connection.shared_spaces());
            assert!(matches!(
                connection.memory(memory_request(extended)?, &cancel).await,
                Err(PortError::Denied(_))
            ));
            // The refused visit is closed. Read everything the peer ever got.
            let drained = async {
                while let Some(Ok(frame)) = server.next().await {
                    assert!(!matches!(decode(frame, &limits), Ok(Inbound::Request(_))));
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), drained).await?;
            // The refusal also spends the visit.
            assert!(matches!(
                connection.memory(overview.clone(), &cancel).await,
                Err(PortError::Denied(_))
            ));
        }

        let (mut server, connection) = memory_visit(&plain, &cancel).await?;
        let expected = memory_reply(
            &overview,
            AssistantMemoryResult::Overview {
                sources: vec![AssistantMemorySource {
                    space: "ideas".into(),
                    shared: false,
                    project: false,
                    online: true,
                    writable: false,
                }],
                can_select: false,
                revision: 0,
                read: Vec::new(),
                write: None,
            },
        )?;
        let (result, sent) = tokio::join!(connection.memory(overview.clone(), &cancel), async {
            let frame = server.next().await.ok_or("no query")??;
            let Inbound::Request(req) = decode(frame, &limits)? else {
                return Err("expected query".into());
            };
            assert_eq!(req.method, METHOD_ASSISTANT_MEMORY);
            assert_eq!(req.params, json!(overview));
            server
                .send(encode_response(&ok_response(req.id, json!(expected)))?)
                .await?;
            TestResult::Ok(())
        });
        sent?;
        assert!(result? == expected);
        Ok(())
    }

    #[tokio::test]
    async fn a_release_is_never_sent_to_a_host_that_only_shares_spaces() -> TestResult {
        let cancel = ConnectCancellation::new();
        let limits = AssistantMemoryConnection::connect_options().limits;
        let granted = memory_ack(
            ASSISTANT_MEMORY_SPACES_MINOR,
            &[ASSISTANT_MEMORY_FEATURE, ASSISTANT_MEMORY_SPACES_FEATURE],
        );
        let (mut server, connection) = memory_visit(&granted, &cancel).await?;
        assert_eq!(
            connection.extensions(),
            AssistantMemoryExtensions {
                spaces: true,
                release: false,
                rescan: false,
                broad_rescan: false,
            }
        );
        let list = AssistantMemoryAction::Release {
            action: harw_protocol::uia::AssistantMemoryReleaseAction::List { offset: 0 },
        };
        assert!(matches!(
            connection.memory(memory_request(list)?, &cancel).await,
            Err(PortError::Denied(_))
        ));
        let drained = async {
            while let Some(Ok(frame)) = server.next().await {
                assert!(!matches!(decode(frame, &limits), Ok(Inbound::Request(_))));
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), drained).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_rescan_is_never_sent_to_a_host_that_only_supports_release() -> TestResult {
        let cancel = ConnectCancellation::new();
        let limits = AssistantMemoryConnection::connect_options().limits;
        let granted = memory_ack(
            ASSISTANT_MEMORY_RELEASE_MINOR,
            &[
                ASSISTANT_MEMORY_FEATURE,
                ASSISTANT_MEMORY_SPACES_FEATURE,
                ASSISTANT_MEMORY_RELEASE_FEATURE,
            ],
        );
        let proof = harw_types::ContentDigest::of(b"review");
        for action in [
            AssistantMemoryAction::PreviewRescan {
                space: "ideas".into(),
                expected: 4,
            },
            AssistantMemoryAction::Rescan {
                space: "ideas".into(),
                expected: 4,
                proof,
            },
            AssistantMemoryAction::RescanStatus { proof },
        ] {
            let (mut server, connection) = memory_visit(&granted, &cancel).await?;
            assert_eq!(
                connection.extensions(),
                AssistantMemoryExtensions {
                    spaces: true,
                    release: true,
                    rescan: false,
                    broad_rescan: false,
                }
            );
            let mut request = memory_request(action)?;
            request.sharing_revision = Some(std::num::NonZeroU64::MIN);
            assert!(matches!(
                connection.memory(request, &cancel).await,
                Err(PortError::Denied(_))
            ));
            let drained = async {
                while let Some(Ok(frame)) = server.next().await {
                    assert!(!matches!(decode(frame, &limits), Ok(Inbound::Request(_))));
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), drained).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_broader_rescan_is_never_sent_to_a_quick_rescan_peer() -> TestResult {
        let cancel = ConnectCancellation::new();
        let limits = AssistantMemoryConnection::connect_options().limits;
        let granted = memory_ack(
            ASSISTANT_MEMORY_RESCAN_MINOR,
            &[
                ASSISTANT_MEMORY_FEATURE,
                ASSISTANT_MEMORY_SPACES_FEATURE,
                ASSISTANT_MEMORY_RELEASE_FEATURE,
                ASSISTANT_MEMORY_RESCAN_FEATURE,
            ],
        );
        let proof = harw_types::ContentDigest::of(b"review");
        for action in [
            AssistantMemoryAction::PreviewBroadRescan {
                space: "ideas".into(),
                expected: 4,
            },
            AssistantMemoryAction::BroadRescan {
                space: "ideas".into(),
                expected: 4,
                proof,
            },
            AssistantMemoryAction::BroadRescanStatus { proof },
            AssistantMemoryAction::CancelBroadRescan { proof },
        ] {
            let (mut server, connection) = memory_visit(&granted, &cancel).await?;
            let extensions = connection.extensions();
            assert!(extensions.rescan && !extensions.broad_rescan);
            let mut request = memory_request(action)?;
            request.sharing_revision = Some(std::num::NonZeroU64::MIN);
            assert!(matches!(
                connection.memory(request, &cancel).await,
                Err(PortError::Denied(_))
            ));
            let drained = async {
                while let Some(Ok(frame)) = server.next().await {
                    assert!(!matches!(decode(frame, &limits), Ok(Inbound::Request(_))));
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), drained).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn acknowledged_shared_memory_is_sent_once() -> TestResult {
        let cancel = ConnectCancellation::new();
        let limits = AssistantMemoryConnection::connect_options().limits;
        let granted = memory_ack(
            ASSISTANT_MEMORY_SPACES_MINOR,
            &[ASSISTANT_MEMORY_FEATURE, ASSISTANT_MEMORY_SPACES_FEATURE],
        );
        let (mut server, connection) = memory_visit(&granted, &cancel).await?;
        assert!(connection.shared_spaces());
        let shared = memory_request(AssistantMemoryAction::Shared {
            action: AssistantSharedMemoryAction::Spaces,
        })?;
        let expected = memory_reply(
            &shared,
            AssistantMemoryResult::Shared {
                result: AssistantSharedMemoryResult::Spaces {
                    revision: 0,
                    rows: Vec::new(),
                    assistants: Vec::new(),
                },
            },
        )?;
        let (result, sent) = tokio::join!(connection.memory(shared.clone(), &cancel), async {
            let frame = server.next().await.ok_or("no query")??;
            let Inbound::Request(req) = decode(frame, &limits)? else {
                return Err("expected query".into());
            };
            assert_eq!(req.method, METHOD_ASSISTANT_MEMORY);
            assert_eq!(req.params, json!(shared));
            // A second request cannot share the visit that is still open.
            assert!(matches!(
                connection.memory(shared.clone(), &cancel).await,
                Err(PortError::Denied(_))
            ));
            server
                .send(encode_response(&ok_response(req.id, json!(expected)))?)
                .await?;
            TestResult::Ok(())
        });
        sent?;
        assert!(result? == expected);
        assert!(!connection.shared_spaces());
        Ok(())
    }

    #[test]
    fn every_kind_offers_and_accepts_only_its_own_feature() {
        let offers = [
            (
                AssistantReview::Learning,
                AssistantLearningConnection::connect_options(),
            ),
            (
                AssistantReview::Memory,
                AssistantMemoryConnection::connect_options(),
            ),
            (
                AssistantReview::Planning,
                AssistantPlanningConnection::connect_options(),
            ),
            (
                AssistantReview::Outreach,
                AssistantOutreachConnection::connect_options(),
            ),
            (
                AssistantReview::Scheduling,
                AssistantSchedulingConnection::connect_options(),
            ),
            (
                AssistantReview::PersonaEditor,
                AssistantPersonaEditorConnection::connect_options(),
            ),
            (
                AssistantReview::LearningControl,
                AssistantLearningControlConnection::connect_options(),
            ),
            (
                AssistantReview::ChatSettings,
                AssistantChatSettingsConnection::connect_options(),
            ),
            (
                AssistantReview::Threads,
                AssistantThreadsConnection::connect_options(),
            ),
            (
                AssistantReview::Intents,
                AssistantIntentsConnection::connect_options(),
            ),
            (
                AssistantReview::Capabilities,
                AssistantCapabilitiesConnection::connect_options(),
            ),
            (
                AssistantReview::Provisioning,
                AssistantProvisioningConnection::connect_options(),
            ),
            (
                AssistantReview::Notices,
                AssistantNoticesConnection::connect_options(),
            ),
            (
                AssistantReview::Approvals,
                AssistantApprovalsConnection::connect_options(),
            ),
            (
                AssistantReview::WorkList,
                AssistantWorkListConnection::connect_options(),
            ),
            (
                AssistantReview::WorkControl,
                AssistantWorkControlConnection::connect_options(),
            ),
            (
                AssistantReview::Watches,
                AssistantWatchesConnection::connect_options(),
            ),
            (
                AssistantReview::Contact,
                AssistantContactConnection::connect_options(),
            ),
            (
                AssistantReview::Policy,
                AssistantPolicyConnection::connect_options(),
            ),
            (
                AssistantReview::Devices,
                AssistantDevicesConnection::connect_options(),
            ),
            (
                AssistantReview::Notebook2,
                AssistantNotebook2Connection::connect_options(),
            ),
            (
                AssistantReview::Automation,
                AssistantAutomationConnection::connect_options(),
            ),
            (
                AssistantReview::Topics,
                AssistantTopicsConnection::connect_options(),
            ),
            (
                AssistantReview::ResultDecision,
                AssistantResultDecisionConnection::connect_options(),
            ),
            (
                AssistantReview::Cooperation,
                AssistantCooperationConnection::connect_options(),
            ),
            (
                AssistantReview::Defense,
                AssistantDefenseConnection::connect_options(),
            ),
            (
                AssistantReview::SessionControl,
                AssistantSessionControlConnection::connect_options(),
            ),
            (
                AssistantReview::Project,
                AssistantProjectConnection::connect_options(),
            ),
        ];
        assert_eq!(
            offers.each_ref().map(|(kind, _)| *kind),
            AssistantReview::ALL
        );
        for (kind, offered) in &offers {
            let mut names = vec![kind.feature()];
            if *kind == AssistantReview::Memory {
                names.push(ASSISTANT_MEMORY_SPACES_FEATURE);
                names.push(ASSISTANT_MEMORY_RELEASE_FEATURE);
                names.push(ASSISTANT_MEMORY_RESCAN_FEATURE);
                names.push(ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE);
            }
            assert_eq!(offered.features, names);
            assert_eq!(offered.requested_caps, Some(SUBMIT_CAPS));
            assert_eq!(
                offered.limits.max_message_bytes,
                MAX_ASSISTANT_REVIEW_MESSAGE_BYTES
            );
            assert_eq!(offered.limits.max_in_flight, 1);

            let ack = |features: &[&str], granted| HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: features.iter().map(|name| (*name).to_owned()).collect(),
                host_epoch: 1,
                granted,
            };
            let own = kind.feature();
            assert!(negotiated(&ack(&[own], SUBMIT_CAPS), offered));
            assert!(!negotiated(&ack(&[own], ClientCaps::OBSERVE), offered));
            assert!(!negotiated(&ack(&[], SUBMIT_CAPS), offered));
            assert!(!negotiated(&ack(&[own, own], SUBMIT_CAPS), offered));
            for other in AssistantReview::ALL {
                assert_eq!(
                    negotiated(&ack(&[other.feature()], SUBMIT_CAPS), offered),
                    other == *kind
                );
            }
        }
    }
}
