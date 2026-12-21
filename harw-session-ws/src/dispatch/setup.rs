//! One exact setup query on an independently negotiated read carrier.

use harw_protocol::session_wire::HelloAck;

use super::*;

const UNAVAILABLE: &str = "Assistant setup unavailable";

pub(super) fn offered(params: &HelloParams) -> bool {
    params
        .features
        .iter()
        .any(|name| name == ASSISTANT_SETUP_FEATURE)
}

pub(super) fn unavailable(id: String) -> ResponseEnvelope {
    error_response(id, error_codes::DENIED, UNAVAILABLE)
}

pub(super) async fn hello(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    mut params: HelloParams,
) -> Result<HelloAck, PortError> {
    let denied = || PortError::Denied(UNAVAILABLE.into());
    if params.features.len() != 1
        || params.requested_caps != Some(ClientCaps::OBSERVE)
        || carrier.bind_gate.is_none()
        || !carrier.reader.setup_available()
    {
        return Err(denied());
    }
    params.features.clear();
    let mut ack = session.hello(params).await?;
    if ack.granted != ClientCaps::OBSERVE || !carrier.reader.setup_available() {
        return Err(denied());
    }
    carrier
        .features
        .set(AssistantFeatures {
            setup: true,
            ..AssistantFeatures::default()
        })
        .map_err(|_| denied())?;
    ack.features = vec![ASSISTANT_SETUP_FEATURE.to_owned()];
    Ok(ack)
}

pub(super) async fn read(carrier: &AssistantCarrier, id: String, params: Value) -> Dispatched {
    // Spend this socket's one query before decoding or awaiting the provider.
    // Malformed input, concurrent calls and a lost reply cannot reopen it.
    if carrier.setup_read.set(()).is_err() || !carrier.reader.setup_available() {
        return Dispatched::Response(unavailable(id));
    }
    let invalid = |id| {
        Dispatched::Response(error_response(
            id,
            error_codes::INVALID_PARAMS,
            "invalid Assistant setup request",
        ))
    };
    let Ok(request) = serde_json::from_value::<AssistantSetupRequest>(params) else {
        return invalid(id);
    };
    if request.validate().is_err() {
        return invalid(id);
    }

    // Do not echo provider details or disclose an answer for another binding.
    let PrivateResponse { value, guard } = match carrier.reader.setup(request.clone()).await {
        Ok(reply) if reply.value.validate_for(&request).is_ok() => reply,
        Ok(_) => return Dispatched::Response(port_error(id, &PortError::NotFound)),
        Err(error) => return Dispatched::Response(error_response(id, error.code(), UNAVAILABLE)),
    };
    if !carrier.reader.setup_available() {
        return Dispatched::Response(unavailable(id));
    }
    let response = encode(id, Ok(value));
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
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
