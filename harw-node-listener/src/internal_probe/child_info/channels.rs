//! One negotiated traffic class on each direct, runtime-authenticated
//! connection. Keep a single bounded request in flight until the reply.
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use harw_node_transport::NodeBody;
use harw_protocol::internal_probe::runtime::{
    self, HEADER, MAX_REQUESTS, MEDIA, REQUEST_BYTES, Route,
};
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use tokio::sync::Semaphore;

use super::{InternalPeerAdmission, Service, child_info_reply};

pub(super) struct Connection {
    route: OnceLock<Route>,
    requests: AtomicUsize,
    permits: Semaphore,
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            route: OnceLock::new(),
            requests: AtomicUsize::new(0),
            permits: Semaphore::new(1),
        }
    }
}

impl Service {
    pub(in crate::internal_probe) fn negotiate_runtime(
        &self,
        peer: &InternalPeerAdmission,
        request: &Request<Incoming>,
        response: &mut Response<NodeBody>,
    ) {
        let mut headers = request.headers().get_all(HEADER).iter();
        let Some(route) = headers
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(Route::from_path)
        else {
            return;
        };
        if headers.next().is_some()
            || !peer.is_live()
            || !peer.attempt.handler.allows_route(route)
            || self.probed.set(peer.attempt.clone()).is_err()
            || self.used_application_route.swap(true, Ordering::AcqRel)
            || self.runtime.route.set(route).is_err()
        {
            return;
        }
        response
            .headers_mut()
            .insert(HEADER, HeaderValue::from_static(route.path()));
    }

    pub(super) async fn receive_runtime(
        &self,
        request: Request<Incoming>,
        route: Route,
    ) -> Response<NodeBody> {
        let forbidden = || child_info_reply(StatusCode::FORBIDDEN);
        let Some(peer) = self.authenticate(&request) else {
            return forbidden();
        };
        if self.runtime.route.get() != Some(&route)
            || !self
                .probed
                .get()
                .is_some_and(|p| Arc::ptr_eq(p, &peer.attempt))
            || !peer.attempt.handler.allows_route(route)
        {
            return forbidden();
        }
        if request.method() != Method::POST
            || request.uri().query().is_some()
            || request.headers().get(header::CONTENT_TYPE) != Some(&HeaderValue::from_static(MEDIA))
            || request
                .headers()
                .get_all(header::CONTENT_TYPE)
                .iter()
                .count()
                != 1
            || request.headers().contains_key(header::UPGRADE)
            || request.headers().contains_key(header::CONTENT_ENCODING)
        {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        let Ok(_permit) = self.runtime.permits.try_acquire() else {
            return child_info_reply(StatusCode::TOO_MANY_REQUESTS);
        };
        if self.runtime.requests.fetch_add(1, Ordering::AcqRel) >= MAX_REQUESTS {
            return child_info_reply(StatusCode::TOO_MANY_REQUESTS);
        }
        let body = tokio::select! {
            biased;
            () = peer.retired() => return forbidden(),
            result = Limited::new(request.into_body(), REQUEST_BYTES).collect() => result,
        };
        let Ok(body) = body else {
            return child_info_reply(StatusCode::BAD_REQUEST);
        };
        if body.trailers().is_some() || !peer.is_live() {
            return forbidden();
        }
        let Some(command) =
            runtime::Signed::<runtime::Request>::decode(&body.to_bytes(), REQUEST_BYTES)
        else {
            return child_info_reply(StatusCode::BAD_REQUEST);
        };
        let payload = command.payload;
        if payload.route != route {
            return forbidden();
        }
        let result = tokio::select! {
            biased;
            () = peer.retired() => return forbidden(),
            result = peer.attempt.handler.runtime_operation(&peer, command) => result,
        };
        let Some(reply) = result.filter(|reply| reply.payload.matches(&payload)) else {
            return forbidden();
        };
        let Some(bytes) = reply.encode(route.response_limit()) else {
            return forbidden();
        };
        if bytes.len() > route.response_limit() || !peer.is_live() {
            return forbidden();
        }
        let mut response = Response::new(harw_node_transport::full_body(bytes));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(MEDIA));
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}
