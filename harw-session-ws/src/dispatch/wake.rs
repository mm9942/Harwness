//! Private DoD registration visits bypass the generic decoder. Neither a
//! serde diagnostic nor an error from a provider may echo the bearer.

use super::{
    Dispatched, HelloParams, PortError, PrivateResponseGuard, RequestEnvelope, SessionPort,
    error_codes, error_response, is_hello, ok_response,
};
use harw_protocol::{
    channel::ClientChannel,
    dod::WakeRequest,
    methods::METHOD_DOD_WAKE,
    session_wire::{HelloAck, features::DOD_WAKE_V1},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) fn requested(features: &[String]) -> bool {
    features.iter().any(|name| name == DOD_WAKE_V1)
}

pub(crate) fn handles(request: &RequestEnvelope) -> bool {
    request.method == METHOD_DOD_WAKE
        || (is_hello(&request.method)
            && request
                .params
                .get("features")
                .and_then(|features| features.as_array())
                .is_some_and(|features| {
                    features
                        .iter()
                        .any(|name| name.as_str() == Some(DOD_WAKE_V1))
                }))
}

/// Before the exchange only an authenticated DoD visit may offer wake.
/// Once acknowledged all other RPCs are excluded for this socket's lifetime.
pub(crate) fn allowed(request: &RequestEnvelope, available: bool, active: bool) -> bool {
    if active || request.method == METHOD_DOD_WAKE {
        return active && available && request.method == METHOD_DOD_WAKE;
    }
    available || !handles(request)
}

pub(crate) fn negotiated(ack: &HelloAck) -> bool {
    ClientChannel::Dod.negotiated_domain_method(METHOD_DOD_WAKE, ack)
}

fn refused(id: String, code: i32) -> Dispatched {
    Dispatched::Response(error_response(id, code, "DoD wake request refused"))
}

/// Called only after the socket driver has checked the authenticated visit.
pub(crate) async fn execute(port: Arc<dyn SessionPort>, request: RequestEnvelope) -> Dispatched {
    let RequestEnvelope {
        id, method, params, ..
    } = request;
    if is_hello(&method) {
        let Ok(hello) = serde_json::from_value::<HelloParams>(params) else {
            return refused(id, error_codes::INVALID_PARAMS);
        };
        if !ClientChannel::Dod.dod_wake_hello(
            hello.wire_minor,
            hello.requested_caps,
            &hello.features,
        ) {
            return refused(id, error_codes::DENIED);
        }
        return match port.hello(hello).await {
            Ok(ack) => match serde_json::to_value(ack) {
                Ok(result) => Dispatched::Response(ok_response(id, result)),
                Err(_) => refused(id, error_codes::INTERNAL),
            },
            Err(error) => refused(id, error.code()),
        };
    }
    if method != METHOD_DOD_WAKE {
        return refused(id, error_codes::METHOD_NOT_FOUND);
    }
    let Ok(query) = serde_json::from_value::<WakeRequest>(params) else {
        return refused(id, error_codes::INVALID_PARAMS);
    };
    if query.validate().is_err() {
        return refused(id, error_codes::INVALID_PARAMS);
    }
    let started = Instant::now();
    let reply = match port.dod_wake(query.clone()).await {
        Ok(reply) if reply.validate_for(&query).is_ok() => reply,
        Ok(_) => return refused(id, error_codes::INTERNAL),
        Err(error) => return refused(id, error.code()),
    };
    let Ok(result) = serde_json::to_value(&reply) else {
        return refused(id, error_codes::INTERNAL);
    };
    Dispatched::GuardedResponse {
        response: ok_response(id, result),
        guard: PrivateResponseGuard::new(move |write| {
            // Recheck expiry on every poll without retaining the request.
            if started.elapsed() >= Duration::from_secs(30)
                || reply.validate_for(&WakeRequest::Inspect).is_err()
            {
                return Err(PortError::Revoked);
            }
            port.while_dod_wake_current(write)
        }),
    }
}
