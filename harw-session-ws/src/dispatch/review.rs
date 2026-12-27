//! Explicit one-shot domain negotiation. The caller cannot switch methods
//! after authentication or use another operation's provider and grants.

use super::*;
use harw_protocol::{
    channel::{
        ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE, ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
        ASSISTANT_MEMORY_RELEASE_FEATURE, ASSISTANT_MEMORY_RELEASE_MINOR,
        ASSISTANT_MEMORY_RESCAN_FEATURE, ASSISTANT_MEMORY_RESCAN_MINOR,
        ASSISTANT_MEMORY_SPACES_FEATURE, ASSISTANT_MEMORY_SPACES_MINOR, AssistantReview as Domain,
        MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    },
    session_wire::{HelloAck, SESSION_WIRE_MINOR},
    uia::{
        AssistantApprovalsRequest, AssistantAutomationRequest, AssistantCapabilitiesRequest,
        AssistantChatSettingsRequest, AssistantContactRequest, AssistantCooperationRequest,
        AssistantDefenseRequest, AssistantDevicesRequest, AssistantIntentsRequest,
        AssistantLearningControlRequest, AssistantNotebook2Request, AssistantNoticesRequest,
        AssistantPersonaEditorRequest, AssistantPolicyRequest, AssistantProjectRequest,
        AssistantProvisioningRequest, AssistantResultDecisionRequest, AssistantSessionRequest,
        AssistantThreadsRequest, AssistantTopicsRequest, AssistantWatchesRequest,
        AssistantWorkControlRequest, AssistantWorkListRequest,
    },
};

const UNAVAILABLE: &str = "Assistant review unavailable";

pub(super) fn offered(params: &HelloParams) -> Option<Domain> {
    params
        .features
        .iter()
        .find_map(|name| Domain::from_feature(name))
}

pub(super) fn unavailable(id: String) -> ResponseEnvelope {
    error_response(id, error_codes::DENIED, UNAVAILABLE)
}

fn available(carrier: &AssistantCarrier, domain: Domain) -> bool {
    match domain {
        Domain::Learning => carrier.reader.learning_available(),
        Domain::Memory => carrier.reader.memory_available(),
        Domain::Planning => carrier.reader.planning_available(),
        Domain::Outreach => carrier.reader.outreach_available(),
        Domain::Scheduling => carrier.reader.scheduling_available(),
        Domain::PersonaEditor => carrier.reader.persona_editor_available(),
        Domain::LearningControl => carrier.reader.learning_control_available(),
        Domain::ChatSettings => carrier.reader.chat_settings_available(),
        Domain::Threads => carrier.reader.threads_available(),
        Domain::Intents => carrier.reader.intents_available(),
        Domain::Capabilities => carrier.reader.capabilities_available(),
        Domain::Provisioning => carrier.reader.provisioning_available(),
        Domain::Notices => carrier.reader.notices_available(),
        Domain::Approvals => carrier.reader.approvals_available(),
        Domain::WorkList => carrier.reader.work_list_available(),
        Domain::WorkControl => carrier.reader.work_control_available(),
        Domain::Watches => carrier.reader.watches_available(),
        Domain::Contact => carrier.reader.contact_available(),
        Domain::Policy => carrier.reader.policy_available(),
        Domain::Devices => carrier.reader.devices_available(),
        Domain::Notebook2 => carrier.reader.notebook2_available(),
        Domain::Automation => carrier.reader.automation_available(),
        Domain::Topics => carrier.reader.topics_available(),
        Domain::ResultDecision => carrier.reader.result_decision_available(),
        Domain::Cooperation => carrier.reader.cooperation_available(),
        Domain::Defense => carrier.reader.defense_available(),
        Domain::SessionControl => carrier.reader.session_control_available(),
        Domain::Project => carrier.reader.project_available(),
    }
}

pub(super) async fn hello(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    mut params: HelloParams,
    domain: Domain,
) -> Result<HelloAck, PortError> {
    let denied = || PortError::Denied(UNAVAILABLE.into());
    if params.features.len() != 1
        || offered(&params) != Some(domain)
        || params.requested_caps != Some(ASSISTANT_SUBMIT_CAPS)
        || carrier.bind_gate.is_none()
        || !available(carrier, domain)
    {
        return Err(denied());
    }
    params.features.clear();
    // The minor alone carries the offer. Only this domain interprets it.
    let spaces = domain == Domain::Memory && params.wire_minor >= ASSISTANT_MEMORY_SPACES_MINOR;
    let release = spaces && params.wire_minor >= ASSISTANT_MEMORY_RELEASE_MINOR;
    let rescan = spaces && params.wire_minor >= ASSISTANT_MEMORY_RESCAN_MINOR;
    let broad_rescan = rescan && params.wire_minor >= ASSISTANT_MEMORY_BROAD_RESCAN_MINOR;
    if domain == Domain::Memory {
        params.wire_minor = params.wire_minor.min(SESSION_WIRE_MINOR);
    }
    let mut ack = session.hello(params).await?;
    if ack.granted != ASSISTANT_SUBMIT_CAPS || !available(carrier, domain) {
        return Err(denied());
    }
    let memory_spaces = spaces && ack.wire_minor == SESSION_WIRE_MINOR;
    let memory_release = release && memory_spaces;
    let memory_rescan = rescan && memory_spaces;
    let memory_broad_rescan = broad_rescan && memory_rescan;
    carrier
        .features
        .set(AssistantFeatures {
            review: Some(domain),
            memory_spaces,
            memory_release,
            memory_rescan,
            memory_broad_rescan,
            ..AssistantFeatures::default()
        })
        .map_err(|_| denied())?;
    ack.features = vec![domain.feature().to_owned()];
    if memory_spaces {
        ack.wire_minor = ASSISTANT_MEMORY_SPACES_MINOR;
        ack.features
            .push(ASSISTANT_MEMORY_SPACES_FEATURE.to_owned());
    }
    if memory_release {
        ack.wire_minor = ASSISTANT_MEMORY_RELEASE_MINOR;
        ack.features
            .push(ASSISTANT_MEMORY_RELEASE_FEATURE.to_owned());
    }
    if memory_rescan {
        ack.wire_minor = ASSISTANT_MEMORY_RESCAN_MINOR;
        ack.features
            .push(ASSISTANT_MEMORY_RESCAN_FEATURE.to_owned());
    }
    if memory_broad_rescan {
        ack.wire_minor = ASSISTANT_MEMORY_BROAD_RESCAN_MINOR;
        ack.features
            .push(ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE.to_owned());
    }
    Ok(ack)
}

pub(super) async fn execute(
    carrier: &AssistantCarrier,
    id: String,
    method: &str,
    params: Value,
    granted: ClientCaps,
) -> Dispatched {
    if carrier.review_used.set(()).is_err() || granted != ASSISTANT_SUBMIT_CAPS {
        return Dispatched::Response(unavailable(id));
    }
    let Some(domain) = Domain::from_method(method) else {
        return Dispatched::Response(unavailable(id));
    };
    if carrier.features.get().and_then(|features| features.review) != Some(domain)
        || !available(carrier, domain)
    {
        return Dispatched::Response(unavailable(id));
    }
    let invalid = |id| {
        Dispatched::Response(error_response(
            id,
            error_codes::INVALID_PARAMS,
            "invalid Assistant review request",
        ))
    };
    // The same answer as a host that does not know the extended variants.
    if domain == Domain::Memory
        && matches!(
            params.pointer("/action/kind").and_then(Value::as_str),
            Some("shared" | "profile" | "rights" | "settings" | "candidates")
        )
        && !carrier
            .features
            .get()
            .is_some_and(|features| features.memory_spaces)
    {
        return invalid(id);
    }
    if domain == Domain::Memory
        && params.pointer("/action/kind").and_then(Value::as_str) == Some("release")
        && !carrier
            .features
            .get()
            .is_some_and(|features| features.memory_release)
    {
        return invalid(id);
    }
    if domain == Domain::Memory
        && matches!(
            params.pointer("/action/kind").and_then(Value::as_str),
            Some("preview_rescan" | "rescan" | "rescan_status")
        )
        && !carrier
            .features
            .get()
            .is_some_and(|features| features.memory_rescan)
    {
        return invalid(id);
    }
    if domain == Domain::Memory
        && matches!(
            params.pointer("/action/kind").and_then(Value::as_str),
            Some(
                "preview_broad_rescan"
                    | "broad_rescan"
                    | "broad_rescan_status"
                    | "cancel_broad_rescan"
            )
        )
        && !carrier
            .features
            .get()
            .is_some_and(|features| features.memory_broad_rescan)
    {
        return invalid(id);
    }
    macro_rules! invoke {
        ($request:ty, $op:ident) => {{
            let Ok(request) = serde_json::from_value::<$request>(params) else {
                return invalid(id);
            };
            if request.validate().is_err() {
                return invalid(id);
            }
            let PrivateResponse { value, guard } = match carrier.reader.$op(request.clone()).await {
                Ok(reply) if reply.value.validate_for(&request).is_ok() => reply,
                Ok(_) => return Dispatched::Response(port_error(id, &PortError::NotFound)),
                Err(error) => {
                    return Dispatched::Response(error_response(id, error.code(), UNAVAILABLE));
                }
            };
            (encode(id, Ok(value)), guard)
        }};
    }
    let (response, guard) = match domain {
        Domain::Learning => invoke!(AssistantLearningRequest, learning),
        Domain::Memory => invoke!(AssistantMemoryRequest, memory),
        Domain::Planning => invoke!(AssistantPlanningRequest, planning),
        Domain::Outreach => invoke!(AssistantOutreachRequest, outreach),
        Domain::Scheduling => invoke!(AssistantSchedulingRequest, scheduling),
        Domain::PersonaEditor => invoke!(AssistantPersonaEditorRequest, persona_editor),
        Domain::LearningControl => invoke!(AssistantLearningControlRequest, learning_control),
        Domain::ChatSettings => invoke!(AssistantChatSettingsRequest, chat_settings),
        Domain::Threads => invoke!(AssistantThreadsRequest, threads),
        Domain::Intents => invoke!(AssistantIntentsRequest, intents),
        Domain::Capabilities => invoke!(AssistantCapabilitiesRequest, capabilities),
        Domain::Provisioning => invoke!(AssistantProvisioningRequest, provisioning),
        Domain::Notices => invoke!(AssistantNoticesRequest, notices),
        Domain::Approvals => invoke!(AssistantApprovalsRequest, approvals),
        Domain::WorkList => invoke!(AssistantWorkListRequest, work_list),
        Domain::WorkControl => invoke!(AssistantWorkControlRequest, work_control),
        Domain::Watches => invoke!(AssistantWatchesRequest, watches),
        Domain::Contact => invoke!(AssistantContactRequest, contact),
        Domain::Policy => invoke!(AssistantPolicyRequest, policy),
        Domain::Devices => invoke!(AssistantDevicesRequest, devices),
        Domain::Notebook2 => invoke!(AssistantNotebook2Request, notebook2),
        Domain::Automation => invoke!(AssistantAutomationRequest, automation),
        Domain::Topics => invoke!(AssistantTopicsRequest, topics),
        Domain::ResultDecision => invoke!(AssistantResultDecisionRequest, result_decision),
        Domain::Cooperation => invoke!(AssistantCooperationRequest, cooperation),
        Domain::Defense => invoke!(AssistantDefenseRequest, defense),
        Domain::SessionControl => invoke!(AssistantSessionRequest, session_control),
        Domain::Project => invoke!(AssistantProjectRequest, project),
    };
    if !available(carrier, domain) {
        return Dispatched::Response(unavailable(response.id));
    }
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_REVIEW_MESSAGE_BYTES)
    {
        Dispatched::GuardedResponse { response, guard }
    } else {
        Dispatched::Response(error_response(
            response.id,
            error_codes::INTERNAL,
            UNAVAILABLE,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_protocol::{
        PortFuture,
        channel::{
            ASSISTANT_LEARNING_FEATURE, ASSISTANT_MEMORY_FEATURE, ASSISTANT_PROJECT_FEATURE,
        },
        methods::{METHOD_ASSISTANT_MEMORY, METHOD_ASSISTANT_PROJECT},
        session_wire::{AttachAck, FrameEnvelope, RespondResult, SessionSummary, SubmitResult},
        uia::{
            AssistantMemoryAccess, AssistantMemoryProfileAction, AssistantMemoryResult,
            AssistantProjectReply, AssistantProjectResult, AssistantSharedMemoryAction,
            AssistantSharedMemoryResult,
        },
    };
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn unused<T: Send + 'static>() -> PortFuture<'static, T> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// Echoes the hello, so the acknowledgement shows the minor it received.
    struct Session;

    impl SessionPort for Session {
        fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async move {
                Ok(HelloAck {
                    wire_minor: params.wire_minor,
                    features: params.features,
                    host_epoch: 7,
                    granted: params.requested_caps.unwrap_or(ClientCaps::NONE),
                })
            })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            unused()
        }
        fn create(&self, _: CreateParams) -> PortFuture<'_, SessionSummary> {
            unused()
        }
        fn attach(&self, _: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            unused()
        }
        fn detach(&self, _: SessionId) -> PortFuture<'_, ()> {
            unused()
        }
        fn history(&self, _: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
            unused()
        }
        fn submit(&self, _: SubmitParams) -> PortFuture<'_, SubmitResult> {
            unused()
        }
        fn interrupt(&self, _: InterruptParams) -> PortFuture<'_, ()> {
            unused()
        }
        fn resume(&self, _: SessionId) -> PortFuture<'_, ()> {
            unused()
        }
        fn close(&self, _: SessionId) -> PortFuture<'_, ()> {
            unused()
        }
        fn respond(&self, _: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
            unused()
        }
        fn set_model(&self, _: SetModelParams) -> PortFuture<'_, ()> {
            unused()
        }
        fn set_mode(&self, _: SetModeParams) -> PortFuture<'_, ()> {
            unused()
        }
        fn set_effort(&self, _: SetEffortParams) -> PortFuture<'_, ()> {
            unused()
        }
    }

    #[derive(Default)]
    struct Reader(AtomicUsize);

    impl AssistantPresentationPort for Reader {
        fn presentation(
            &self,
            _: AssistantInstanceId,
        ) -> PortFuture<'_, AssistantPresentationSnapshot> {
            unused()
        }
        fn learning_available(&self) -> bool {
            true
        }
        fn memory_available(&self) -> bool {
            true
        }
        fn memory(
            &self,
            request: AssistantMemoryRequest,
        ) -> PortFuture<'_, PrivateResponse<AssistantMemoryReply>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                Ok(PrivateResponse {
                    value: AssistantMemoryReply {
                        instance: request.instance,
                        definition: request.definition,
                        config_revision: request.config_revision,
                        grant_revision: request.grant_revision,
                        sharing_revision: std::num::NonZeroU64::MIN,
                        checked_at: jiff::Timestamp::UNIX_EPOCH,
                        expires_at: jiff::Timestamp::MAX,
                        access: AssistantMemoryAccess::default(),
                        writable: false,
                        partial: false,
                        result: AssistantMemoryResult::Shared {
                            result: AssistantSharedMemoryResult::Spaces {
                                revision: 0,
                                rows: Vec::new(),
                                assistants: Vec::new(),
                            },
                        },
                    },
                    guard: PrivateResponseGuard::new(|write| write()),
                })
            })
        }
        fn project_available(&self) -> bool {
            true
        }
        fn project(
            &self,
            request: AssistantProjectRequest,
        ) -> PortFuture<'_, PrivateResponse<AssistantProjectReply>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                let time = |text: &str| {
                    text.parse::<jiff::Timestamp>()
                        .map_err(|_| PortError::NotFound)
                };
                Ok(PrivateResponse {
                    value: AssistantProjectReply {
                        instance: request.instance,
                        definition: request.definition,
                        config_revision: request.config_revision,
                        grant_revision: request.grant_revision,
                        checked_at: time("2026-01-01T00:00:00Z")?,
                        expires_at: time("2026-01-01T00:01:00Z")?,
                        writable: false,
                        result: AssistantProjectResult::View { rows: Vec::new() },
                    },
                    guard: PrivateResponseGuard::new(|write| write()),
                })
            })
        }
    }

    fn open() -> (Ports, Arc<Reader>) {
        let reader = Arc::new(Reader::default());
        let ports = Ports::assistant_with_carrier_gate(Arc::new(Session), reader.clone(), |_| {});
        (ports, reader)
    }

    async fn call(ports: &Ports, granted: ClientCaps, method: &str, params: Value) -> Dispatched {
        let request = RequestEnvelope {
            jsonrpc: "2.0".to_owned(),
            id: "r-1".to_owned(),
            method: method.to_owned(),
            params,
            protocol: Default::default(),
        };
        dispatch_ports(ports, granted, request).await
    }

    async fn greet(ports: &Ports, minor: u32, features: &[&str]) -> TestResult<Option<HelloAck>> {
        let params = json!({
            "client_label": "fixture", "wire_minor": minor, "features": features,
            "requested_caps": ASSISTANT_SUBMIT_CAPS,
        });
        let Dispatched::Response(response) =
            call(ports, ClientCaps::NONE, METHOD_SESSION_HELLO, params).await
        else {
            return Err("unexpected hello outcome".into());
        };
        Ok(response.result.map(serde_json::from_value).transpose()?)
    }

    fn shared() -> Value {
        json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "gateway", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "first" },
                "coordinator": { "node": "gateway", "key_fingerprint": vec![1; 32], "epoch": 7 }
            },
            "definition": { "id": "fixture", "revision": 3, "digest": "ab".repeat(32) },
            "config_revision": 7, "grant_revision": 4, "sharing_revision": null,
            "action": { "kind": "shared", "action": json!(AssistantSharedMemoryAction::Spaces) },
        })
    }

    #[tokio::test]
    async fn only_the_minor_of_memory_offers_shared_spaces() -> TestResult {
        let (base, extra) = (ASSISTANT_MEMORY_FEATURE, ASSISTANT_MEMORY_SPACES_FEATURE);
        for (minor, wire, features) in [
            (1, 1, vec![base]),
            (SESSION_WIRE_MINOR, SESSION_WIRE_MINOR, vec![base]),
            (
                ASSISTANT_MEMORY_SPACES_MINOR,
                ASSISTANT_MEMORY_SPACES_MINOR,
                vec![base, extra],
            ),
            (
                ASSISTANT_MEMORY_RELEASE_MINOR,
                ASSISTANT_MEMORY_RELEASE_MINOR,
                vec![base, extra, ASSISTANT_MEMORY_RELEASE_FEATURE],
            ),
            (
                ASSISTANT_MEMORY_RESCAN_MINOR,
                ASSISTANT_MEMORY_RESCAN_MINOR,
                vec![
                    base,
                    extra,
                    ASSISTANT_MEMORY_RELEASE_FEATURE,
                    ASSISTANT_MEMORY_RESCAN_FEATURE,
                ],
            ),
            (
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
                vec![
                    base,
                    extra,
                    ASSISTANT_MEMORY_RELEASE_FEATURE,
                    ASSISTANT_MEMORY_RESCAN_FEATURE,
                    ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE,
                ],
            ),
        ] {
            let ack = greet(&open().0, minor, &[base]).await?.ok_or("refused")?;
            assert_eq!(ack.wire_minor, wire);
            assert_eq!(ack.features, features);
        }
        // The name itself is never an offer.
        let minor = ASSISTANT_MEMORY_SPACES_MINOR;
        assert!(greet(&open().0, minor, &[base, extra]).await?.is_none());
        // Another review keeps its own minor and gains no feature.
        for minor in [minor, ASSISTANT_MEMORY_BROAD_RESCAN_MINOR] {
            let ack = greet(&open().0, minor, &[ASSISTANT_LEARNING_FEATURE])
                .await?
                .ok_or("refused")?;
            assert_eq!(ack.wire_minor, minor);
            assert_eq!(ack.features, [ASSISTANT_LEARNING_FEATURE]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_release_reaches_the_reader_only_with_its_own_minor() -> TestResult {
        for (minor, admitted) in [
            (SESSION_WIRE_MINOR, false),
            (ASSISTANT_MEMORY_SPACES_MINOR, false),
            (ASSISTANT_MEMORY_RELEASE_MINOR, true),
        ] {
            let (ports, reader) = open();
            greet(&ports, minor, &[ASSISTANT_MEMORY_FEATURE])
                .await?
                .ok_or("refused")?;
            let mut params = shared();
            params["action"] = json!({"kind": "release", "action": {"kind": "list", "offset": 0}});
            let caps = ASSISTANT_SUBMIT_CAPS;
            let answer = call(&ports, caps, METHOD_ASSISTANT_MEMORY, params).await;
            if !admitted {
                assert!(matches!(
                    answer,
                    Dispatched::Response(response) if response
                        .error
                        .as_ref()
                        .is_some_and(|error| error.code == error_codes::INVALID_PARAMS)
                ));
            }
            assert_eq!(reader.0.load(Ordering::Relaxed), usize::from(admitted));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_rescan_reaches_the_reader_only_with_its_own_minor() -> TestResult {
        let proof = "ab".repeat(32);
        for (action, required) in [
            (
                json!({"kind": "preview_rescan", "space": "ideas", "expected": 4}),
                ASSISTANT_MEMORY_RESCAN_MINOR,
            ),
            (
                json!({"kind": "rescan", "space": "ideas", "expected": 4, "proof": proof}),
                ASSISTANT_MEMORY_RESCAN_MINOR,
            ),
            (
                json!({"kind": "rescan_status", "proof": proof}),
                ASSISTANT_MEMORY_RESCAN_MINOR,
            ),
            (
                json!({"kind": "preview_broad_rescan", "space": "ideas", "expected": 4}),
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
            ),
            (
                json!({"kind": "broad_rescan", "space": "ideas", "expected": 4, "proof": proof}),
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
            ),
            (
                json!({"kind": "broad_rescan_status", "proof": proof}),
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
            ),
            (
                json!({"kind": "cancel_broad_rescan", "proof": proof}),
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
            ),
        ] {
            for minor in [
                SESSION_WIRE_MINOR,
                ASSISTANT_MEMORY_SPACES_MINOR,
                ASSISTANT_MEMORY_RELEASE_MINOR,
                ASSISTANT_MEMORY_RESCAN_MINOR,
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
            ] {
                let admitted = minor >= required;
                let (ports, reader) = open();
                greet(&ports, minor, &[ASSISTANT_MEMORY_FEATURE])
                    .await?
                    .ok_or("refused")?;
                let mut params = shared();
                params["sharing_revision"] = json!(1);
                params["action"] = action.clone();
                let answer = call(
                    &ports,
                    ASSISTANT_SUBMIT_CAPS,
                    METHOD_ASSISTANT_MEMORY,
                    params,
                )
                .await;
                if !admitted {
                    assert!(matches!(
                        answer,
                        Dispatched::Response(response) if response
                            .error
                            .as_ref()
                            .is_some_and(|error| error.code == error_codes::INVALID_PARAMS)
                    ));
                }
                assert_eq!(reader.0.load(Ordering::Relaxed), usize::from(admitted));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn shared_action_reaches_the_reader_only_when_negotiated() -> TestResult {
        for (minor, admitted) in [
            (SESSION_WIRE_MINOR, false),
            (ASSISTANT_MEMORY_SPACES_MINOR, true),
        ] {
            let (ports, reader) = open();
            greet(&ports, minor, &[ASSISTANT_MEMORY_FEATURE])
                .await?
                .ok_or("refused")?;
            let caps = ASSISTANT_SUBMIT_CAPS;
            match call(&ports, caps, METHOD_ASSISTANT_MEMORY, shared()).await {
                Dispatched::GuardedResponse { response, .. } => {
                    assert!(admitted && response.error.is_none());
                }
                Dispatched::Response(response) => {
                    let code = response.error.map(|error| error.code);
                    assert!(!admitted);
                    assert_eq!(code, Some(error_codes::INVALID_PARAMS));
                }
                _ => return Err("unexpected outcome".into()),
            }
            assert_eq!(reader.0.load(Ordering::Relaxed), usize::from(admitted));
            // Either answer has spent the visit.
            let again = call(&ports, caps, METHOD_ASSISTANT_MEMORY, shared()).await;
            assert!(matches!(
                again,
                Dispatched::Response(response)
                    if response.error.as_ref().is_some_and(|error| error.code == error_codes::DENIED)
            ));
            assert_eq!(reader.0.load(Ordering::Relaxed), usize::from(admitted));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_profile_action_is_gated_like_a_shared_one() -> TestResult {
        gated(json!({
            "kind": "profile", "action": json!(AssistantMemoryProfileAction::Inspect),
        }))
        .await
    }

    #[tokio::test]
    async fn a_list_of_waiting_texts_is_gated_like_a_shared_action() -> TestResult {
        gated(json!({
            "kind": "candidates", "action": json!({ "kind": "list", "offset": 0 }),
        }))
        .await
    }

    async fn gated(action: Value) -> TestResult {
        let mut request = shared();
        request["action"] = action;
        for (minor, admitted) in [
            (SESSION_WIRE_MINOR, false),
            (ASSISTANT_MEMORY_SPACES_MINOR, true),
        ] {
            let (ports, reader) = open();
            greet(&ports, minor, &[ASSISTANT_MEMORY_FEATURE])
                .await?
                .ok_or("refused")?;
            let caps = ASSISTANT_SUBMIT_CAPS;
            let answer = call(&ports, caps, METHOD_ASSISTANT_MEMORY, request.clone()).await;
            let Dispatched::Response(response) = answer else {
                return Err("unexpected outcome".into());
            };
            // The fixture answers with a shared result, which never fits here.
            let code = response.error.ok_or("accepted")?.code;
            assert_eq!(code == error_codes::INVALID_PARAMS, !admitted);
            assert_eq!(reader.0.load(Ordering::Relaxed), usize::from(admitted));
        }
        Ok(())
    }

    fn projects() -> TestResult<Value> {
        let mut list = shared();
        list["action"] = json!({ "kind": "list" });
        list.as_object_mut()
            .ok_or("no request")?
            .remove("sharing_revision");
        Ok(list)
    }

    fn denied(answer: &Dispatched) -> bool {
        matches!(
            answer,
            Dispatched::Response(response)
                if response.error.as_ref().is_some_and(|error| error.code == error_codes::DENIED)
        )
    }

    #[tokio::test]
    async fn a_project_visit_serves_exactly_one_project_request() -> TestResult {
        let (ports, reader) = open();
        let ack = greet(&ports, SESSION_WIRE_MINOR, &[ASSISTANT_PROJECT_FEATURE])
            .await?
            .ok_or("refused")?;
        assert_eq!(ack.features, [ASSISTANT_PROJECT_FEATURE]);
        let caps = ASSISTANT_SUBMIT_CAPS;
        let answer = call(&ports, caps, METHOD_ASSISTANT_PROJECT, projects()?).await;
        let Dispatched::GuardedResponse { response, .. } = answer else {
            return Err("unexpected outcome".into());
        };
        assert!(response.error.is_none());
        assert_eq!(reader.0.load(Ordering::Relaxed), 1);
        let again = call(&ports, caps, METHOD_ASSISTANT_PROJECT, projects()?).await;
        assert!(denied(&again));
        assert_eq!(reader.0.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn another_visit_never_reaches_the_projects() -> TestResult {
        let (ports, reader) = open();
        greet(&ports, SESSION_WIRE_MINOR, &[ASSISTANT_MEMORY_FEATURE])
            .await?
            .ok_or("refused")?;
        let caps = ASSISTANT_SUBMIT_CAPS;
        let answer = call(&ports, caps, METHOD_ASSISTANT_PROJECT, projects()?).await;
        assert!(denied(&answer));
        assert_eq!(reader.0.load(Ordering::Relaxed), 0);
        Ok(())
    }
}
