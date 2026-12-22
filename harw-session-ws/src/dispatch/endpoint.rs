//! Mutually exclusive endpoint feature. The authenticated reader owns
//! membership, exact grants, expiry and delivery authorization.
use super::*;
use harw_protocol::{
    endpoint::{EndpointRequest, FEATURE, FEATURE_V2, V2_MINOR, context},
    session_wire::{HelloAck, SESSION_WIRE_MINOR},
};

pub(super) fn offered(params: &HelloParams) -> bool {
    params
        .features
        .iter()
        .any(|name| name == FEATURE || name == context::FEATURE)
}

pub(super) fn unavailable(id: String) -> ResponseEnvelope {
    error_response(id, error_codes::DENIED, "Endpoint diagnostics unavailable")
}

pub(super) async fn hello(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    mut params: HelloParams,
) -> Result<HelloAck, PortError> {
    let context = params.features.as_slice() == [context::FEATURE];
    let available = || {
        if context {
            carrier.reader.session_context_available()
        } else {
            carrier.reader.endpoint_available()
        }
    };
    if !offered(&params)
        || params.features.len() != 1
        || params.requested_caps != Some(ClientCaps::OBSERVE)
        || carrier.bind_gate.is_none()
        || !available()
    {
        return Err(PortError::Denied("Endpoint diagnostics unavailable".into()));
    }
    params.features.clear();
    // A second offered name is refused above. The minor alone offers v2.
    let offered_v2 = !context && params.wire_minor >= V2_MINOR;
    params.wire_minor = params.wire_minor.min(SESSION_WIRE_MINOR);
    let mut ack = session.hello(params).await?;
    if ack.granted != ClientCaps::OBSERVE || !available() {
        return Err(PortError::Revoked);
    }
    let endpoint_v2 = offered_v2 && ack.wire_minor == SESSION_WIRE_MINOR;
    carrier
        .features
        .set(AssistantFeatures {
            endpoint: !context,
            endpoint_v2,
            session_context: context,
            ..AssistantFeatures::default()
        })
        .map_err(|_| PortError::Revoked)?;
    ack.features = vec![if context { context::FEATURE } else { FEATURE }.into()];
    if endpoint_v2 {
        ack.wire_minor = V2_MINOR;
        ack.features.push(FEATURE_V2.into());
    }
    Ok(ack)
}

pub(super) async fn read_context(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
) -> Dispatched {
    let unavailable = |id| Dispatched::Response(port_error(id, &PortError::NotFound));
    let Ok(request) = serde_json::from_value::<context::Request>(params) else {
        return unavailable(id);
    };
    if !request.valid()
        || !carrier.reader.session_context_available()
        || carrier.context_read.set(()).is_err()
    {
        return unavailable(id);
    }
    let Ok(PrivateResponse { value, guard }) =
        carrier.reader.session_context(request.clone()).await
    else {
        return unavailable(id);
    };
    if !carrier.reader.session_context_available() || !value.valid_for(&request) {
        return unavailable(id);
    }
    let response = encode(id, Ok(value));
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
    {
        Dispatched::GuardedResponse { response, guard }
    } else {
        unavailable(response.id)
    }
}

pub(super) async fn execute(carrier: &AssistantCarrier, id: String, params: Value) -> Dispatched {
    let unavailable = |id| Dispatched::Response(port_error(id, &PortError::NotFound));
    let Ok(request) = serde_json::from_value::<EndpointRequest>(params) else {
        return unavailable(id);
    };
    if !request.valid()
        || !carrier.reader.endpoint_available()
        || (request.requires_v2()
            && !carrier
                .features
                .get()
                .is_some_and(|features| features.endpoint_v2))
    {
        return unavailable(id);
    }
    let Ok(PrivateResponse { value, guard }) = carrier.reader.endpoint(request.clone()).await
    else {
        return unavailable(id);
    };
    if !carrier.reader.endpoint_available() || !value.valid_for(&request) {
        return unavailable(id);
    }
    let response = encode(id, Ok(value));
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
    {
        Dispatched::GuardedResponse { response, guard }
    } else {
        unavailable(response.id)
    }
}
