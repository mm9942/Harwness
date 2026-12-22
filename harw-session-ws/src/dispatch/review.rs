//! Explicit one-shot domain negotiation. The caller cannot switch methods
//! after authentication or use another operation's provider and grants.

use super::*;
use harw_protocol::{
    channel::{AssistantReview as Domain, MAX_ASSISTANT_REVIEW_MESSAGE_BYTES},
    session_wire::HelloAck,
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
    let mut ack = session.hello(params).await?;
    if ack.granted != ASSISTANT_SUBMIT_CAPS || !available(carrier, domain) {
        return Err(denied());
    }
    carrier
        .features
        .set(AssistantFeatures {
            review: Some(domain),
            ..AssistantFeatures::default()
        })
        .map_err(|_| denied())?;
    ack.features = vec![domain.feature().to_owned()];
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
