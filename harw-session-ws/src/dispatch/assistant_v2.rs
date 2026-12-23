//! Second conversation version on the ordinary Assistant visit, and the live
//! view on a visit of its own. The reader owns membership, grants, threads and
//! the delivery check of each private reply.

use harw_protocol::{
    channel::ASSISTANT_TURN_LIVE_FEATURE,
    methods::METHOD_ASSISTANT_TURN_LIVE,
    session_wire::HelloAck,
    uia::{
        AssistantAttachmentCapabilityRequest, AssistantAttachmentPutRequest,
        AssistantAttachmentReadRequest, AssistantHistoryV2Request, AssistantLiveAction,
        AssistantLiveRequest, AssistantSubmitV2Outcome, AssistantSubmitV2Reply,
        AssistantSubmitV2Request, MAX_ASSISTANT_ATTACHMENT_MESSAGE_BYTES,
        MAX_ASSISTANT_HISTORY_MESSAGE_BYTES, MAX_ASSISTANT_LIVE_MESSAGE_BYTES,
        MAX_ASSISTANT_SUBMIT_V2_MESSAGE_BYTES,
    },
};

use super::*;

const UNAVAILABLE: &str = "Assistant conversation unavailable";

pub(super) fn offered(params: &HelloParams) -> bool {
    params
        .features
        .iter()
        .any(|name| name == ASSISTANT_TURN_LIVE_FEATURE)
}

pub(super) fn unavailable(id: String) -> ResponseEnvelope {
    error_response(id, error_codes::DENIED, UNAVAILABLE)
}

/// Open the exclusive live visit. A device without the send right may only
/// watch, so the host may grant less than was requested.
pub(super) async fn hello(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    mut params: HelloParams,
) -> Result<HelloAck, PortError> {
    let denied = || PortError::Denied(UNAVAILABLE.into());
    let requested = params
        .requested_caps
        .filter(|caps| *caps == ClientCaps::OBSERVE || *caps == ASSISTANT_SUBMIT_CAPS)
        .ok_or_else(denied)?;
    if params.features.len() != 1
        || !offered(&params)
        || carrier.bind_gate.is_none()
        || !carrier.reader.turn_live_available()
    {
        return Err(denied());
    }
    params.features.clear();
    let mut ack = session.hello(params).await?;
    if (ack.granted != requested && ack.granted != ClientCaps::OBSERVE)
        || !carrier.reader.turn_live_available()
    {
        return Err(denied());
    }
    carrier
        .features
        .set(AssistantFeatures {
            turn_live: true,
            ..AssistantFeatures::default()
        })
        .map_err(|_| denied())?;
    ack.features = vec![ASSISTANT_TURN_LIVE_FEATURE.to_owned()];
    Ok(ack)
}

/// Whether this request may pass a waiting poll. A request without a readable
/// action takes its turn like a poll.
pub(super) fn is_live_control(method: &str, params: &Value) -> bool {
    method == METHOD_ASSISTANT_TURN_LIVE
        && params
            .get("action")
            .and_then(|action| action.get("kind"))
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "next")
}

fn invalid(id: String) -> Dispatched {
    Dispatched::Response(error_response(
        id,
        error_codes::INVALID_PARAMS,
        "invalid Assistant conversation request",
    ))
}

fn refused(id: String, error: &PortError) -> Dispatched {
    Dispatched::Response(error_response(id, error.code(), UNAVAILABLE))
}

fn decoded<T: DeserializeOwned>(params: Value, valid: impl FnOnce(&T) -> bool) -> Option<T> {
    serde_json::from_value(params).ok().filter(valid)
}

fn fits(response: &ResponseEnvelope, limit: usize) -> bool {
    response.error.is_none()
        && crate::codec::encode_response(response).is_ok_and(|message| message.len() <= limit)
}

/// Only an exact answer within its limit leaves under its delivery guard.
/// Nothing from the reader is echoed otherwise.
fn guarded<T: Serialize>(
    id: String,
    reply: Result<PrivateResponse<T>, PortError>,
    current: impl FnOnce() -> bool,
    valid: impl FnOnce(&T) -> bool,
    limit: usize,
) -> Dispatched {
    let PrivateResponse { value, guard } = match reply {
        Ok(reply) => reply,
        Err(error) => return refused(id, &error),
    };
    if !current() {
        return Dispatched::Response(unavailable(id));
    }
    if !valid(&value) {
        return refused(id, &PortError::NotFound);
    }
    let response = encode(id, Ok(value));
    if fits(&response, limit) {
        Dispatched::GuardedResponse { response, guard }
    } else {
        Dispatched::Response(error_response(
            response.id,
            error_codes::INTERNAL,
            UNAVAILABLE,
        ))
    }
}

pub(super) async fn live(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
    granted: ClientCaps,
) -> Dispatched {
    let Some(request) = decoded(params, |request: &AssistantLiveRequest| {
        request.validate().is_ok()
    }) else {
        return invalid(id);
    };
    let watching = matches!(request.action, AssistantLiveAction::Next { .. });
    if (!watching && granted != ASSISTANT_SUBMIT_CAPS) || !carrier.reader.turn_live_available() {
        return Dispatched::Response(unavailable(id));
    }
    let reply = carrier.reader.turn_live(request.clone()).await;
    guarded(
        id,
        reply,
        || carrier.reader.turn_live_available(),
        |value| value.validate_for(&request).is_ok(),
        MAX_ASSISTANT_LIVE_MESSAGE_BYTES,
    )
}

pub(super) async fn history(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
    negotiated: AssistantFeatures,
) -> Dispatched {
    let Some(request) = decoded(params, |request: &AssistantHistoryV2Request| {
        request.validate().is_ok()
    }) else {
        return invalid(id);
    };
    if !carrier.reader.history_v2_available() {
        return Dispatched::Response(unavailable(id));
    }
    // Both submit versions accept a proof of the canonical conversation.
    let issue_proof = request.before.is_none()
        && ((negotiated.submit && carrier.reader.submit_available())
            || (negotiated.submit_v2 && carrier.reader.submit_v2_available()));
    let reply = carrier
        .reader
        .history_v2(request.clone(), issue_proof)
        .await
        .map(|mut private| {
            if !issue_proof {
                private.value.submit_proof = None;
            }
            private
        });
    guarded(
        id,
        reply,
        || carrier.reader.history_v2_available(),
        |value| value.validate_for(&request).is_ok(),
        MAX_ASSISTANT_HISTORY_MESSAGE_BYTES,
    )
}

pub(super) async fn submit(carrier: &AssistantCarrier, id: String, params: Value) -> Dispatched {
    let Some(request) = decoded(params, |request: &AssistantSubmitV2Request| {
        request.validate().is_ok()
    }) else {
        return invalid(id);
    };
    if !carrier.reader.submit_v2_available() {
        return Dispatched::Response(unavailable(id));
    }
    let answer = |outcome| AssistantSubmitV2Reply {
        request_id: request.request_id.clone(),
        thread_id: request.thread_id.clone(),
        outcome,
    };
    // The turn may have run. Any doubt from here on asks for a refresh and
    // claims neither success nor failure. The port is never called again.
    let refresh = |id| {
        Dispatched::Response(encode(
            id,
            Ok(answer(AssistantSubmitV2Outcome::RefreshRequired)),
        ))
    };
    let AssistantSubmissionV2Response { outcome, guard } =
        match carrier.reader.submit_v2(request.clone()).await {
            Ok(response) => response,
            Err(error) => return refused(id, &error),
        };
    let (Some(guard), reply) = (guard, answer(outcome)) else {
        return refresh(id);
    };
    if reply.outcome == AssistantSubmitV2Outcome::RefreshRequired
        || reply.validate_for(&request).is_err()
        || !carrier.reader.submit_v2_available()
    {
        return refresh(id);
    }
    let response = encode(id, Ok(reply));
    if fits(&response, MAX_ASSISTANT_SUBMIT_V2_MESSAGE_BYTES) {
        Dispatched::GuardedResponse { response, guard }
    } else {
        refresh(response.id)
    }
}

pub(super) async fn attachment_put(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
) -> Dispatched {
    let Some(request) = decoded(params, |request: &AssistantAttachmentPutRequest| {
        request.validate().is_ok()
    }) else {
        return invalid(id);
    };
    if !carrier.reader.attachment_put_available() {
        return Dispatched::Response(unavailable(id));
    }
    let reply = carrier.reader.attachment_put(request.clone()).await;
    guarded(
        id,
        reply,
        || carrier.reader.attachment_put_available(),
        |value| value.validate_for(&request).is_ok(),
        MAX_ASSISTANT_ATTACHMENT_MESSAGE_BYTES,
    )
}

pub(super) async fn attachment_read(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
) -> Dispatched {
    let Some(request) = decoded(params, |request: &AssistantAttachmentReadRequest| {
        request.validate().is_ok()
    }) else {
        return invalid(id);
    };
    if !carrier.reader.attachment_read_available() {
        return Dispatched::Response(unavailable(id));
    }
    let reply = carrier.reader.attachment_read(request.clone()).await;
    guarded(
        id,
        reply,
        || carrier.reader.attachment_read_available(),
        |value| value.validate_for(&request).is_ok(),
        MAX_ASSISTANT_ATTACHMENT_MESSAGE_BYTES,
    )
}

pub(super) async fn attachment_capability(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
) -> Dispatched {
    let Some(request) = decoded(params, |request: &AssistantAttachmentCapabilityRequest| {
        request.validate().is_ok()
    }) else {
        return invalid(id);
    };
    if !carrier.reader.attachment_capability_available() {
        return Dispatched::Response(unavailable(id));
    }
    let reply = carrier.reader.attachment_capability(request.clone()).await;
    guarded(
        id,
        reply,
        || carrier.reader.attachment_capability_available(),
        |value| value.validate_for(&request).is_ok(),
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}
