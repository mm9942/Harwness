//! One settings read or CAS per authenticated, independently negotiated visit.

use harw_protocol::session_wire::HelloAck;

use super::*;

const UNAVAILABLE: &str = "Assistant settings unavailable";

pub(super) fn offered(params: &HelloParams) -> bool {
    params
        .features
        .iter()
        .any(|name| name == ASSISTANT_SETTINGS_FEATURE || name == ASSISTANT_LIFECYCLE_FEATURE)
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
    let lifecycle = params
        .features
        .iter()
        .any(|name| name == ASSISTANT_LIFECYCLE_FEATURE);
    let available = || {
        if lifecycle {
            carrier.reader.lifecycle_available()
        } else {
            carrier.reader.settings_available()
        }
    };
    if params.features.len() != 1
        || params.requested_caps != Some(ASSISTANT_SUBMIT_CAPS)
        || carrier.bind_gate.is_none()
        || !available()
    {
        return Err(denied());
    }
    params.features.clear();
    let mut ack = session.hello(params).await?;
    if ack.granted != ASSISTANT_SUBMIT_CAPS || !available() {
        return Err(denied());
    }
    carrier
        .features
        .set(AssistantFeatures {
            settings: !lifecycle,
            lifecycle,
            ..AssistantFeatures::default()
        })
        .map_err(|_| denied())?;
    let feature = if lifecycle {
        ASSISTANT_LIFECYCLE_FEATURE
    } else {
        ASSISTANT_SETTINGS_FEATURE
    };
    ack.features = vec![feature.to_owned()];
    Ok(ack)
}

pub(super) async fn execute(carrier: &AssistantCarrier, id: String, params: Value) -> Dispatched {
    // Spend this socket's one query before decoding or awaiting the provider.
    // Malformed input, concurrent calls and a lost reply cannot reopen it.
    if carrier.settings_used.set(()).is_err() || !carrier.reader.settings_available() {
        return Dispatched::Response(unavailable(id));
    }
    let invalid = |id| {
        Dispatched::Response(error_response(
            id,
            error_codes::INVALID_PARAMS,
            "invalid Assistant settings request",
        ))
    };
    let Ok(request) = serde_json::from_value::<AssistantSettingsRequest>(params) else {
        return invalid(id);
    };
    if request.validate().is_err() {
        return invalid(id);
    }

    // Do not echo provider details or disclose an answer for another binding.
    let PrivateResponse { value, guard } = match carrier.reader.settings(request.clone()).await {
        Ok(reply) if reply.value.validate_for(&request).is_ok() => reply,
        Ok(_) => return Dispatched::Response(port_error(id, &PortError::NotFound)),
        Err(error) => return Dispatched::Response(error_response(id, error.code(), UNAVAILABLE)),
    };
    if !carrier.reader.settings_available() {
        return Dispatched::Response(unavailable(id));
    }
    release(id, PrivateResponse { value, guard })
}

pub(super) async fn lifecycle(carrier: &AssistantCarrier, id: String, params: Value) -> Dispatched {
    // Spend this socket's one query before decoding or awaiting the provider.
    // Malformed input, concurrent calls and a lost reply cannot reopen it.
    if carrier.settings_used.set(()).is_err() || !carrier.reader.lifecycle_available() {
        return Dispatched::Response(unavailable(id));
    }
    let invalid = |id| {
        Dispatched::Response(error_response(
            id,
            error_codes::INVALID_PARAMS,
            "invalid Assistant lifecycle request",
        ))
    };
    let Ok(request) = serde_json::from_value::<AssistantLifecycleRequest>(params) else {
        return invalid(id);
    };
    if request.validate().is_err() {
        return invalid(id);
    }

    // Do not echo provider details or disclose an answer for another binding.
    let PrivateResponse { value, guard } = match carrier.reader.lifecycle(request.clone()).await {
        Ok(reply) if reply.value.validate_for(&request).is_ok() => reply,
        Ok(_) => return Dispatched::Response(port_error(id, &PortError::NotFound)),
        Err(error) => return Dispatched::Response(error_response(id, error.code(), UNAVAILABLE)),
    };
    if !carrier.reader.lifecycle_available() {
        return Dispatched::Response(unavailable(id));
    }
    release(id, PrivateResponse { value, guard })
}

fn release<T: serde::Serialize>(
    id: String,
    PrivateResponse { value, guard }: PrivateResponse<T>,
) -> Dispatched {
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
