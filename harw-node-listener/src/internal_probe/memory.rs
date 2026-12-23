//! Independent, opt-in MemoryPort on an authenticated Internal live route.
//! ChildInfo attempts, rollover probes and client ingress do not mount it.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_node_transport::NodeBody;
mod frame;
use harw_protocol::internal_probe::memory::{
    CAPABILITY, CAPABILITY_HEADER, MAX_REQUEST, MAX_RESPONSE, MEDIA_TYPE, MemoryPage, MemoryRead,
};
use harw_types::NodeId;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;

use super::{
    InternalMemoryAdmission, Probe,
    peer_work::{exact_header, reply},
};

/// The peer proof only authenticates the transport. Every read, including a
/// recheck, must independently resolve a live, owner-approved source grant.
/// Invoke publish once on a blocking worker, under the source guards.
/// Publication returns true only after the transport has taken the frame.
pub trait InternalMemoryHandler: Send + Sync {
    fn read(
        &self,
        admission: InternalMemoryAdmission,
        command: MemoryRead,
        publish: Box<dyn FnOnce(MemoryPage) -> bool + Send>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[derive(Clone)]
pub(super) struct Connection {
    handler: Arc<dyn InternalMemoryHandler>,
    local_node: NodeId,
    local_key: [u8; 32],
    negotiated: Arc<OnceLock<(NodeId, [u8; 32])>>,
    used: Arc<AtomicBool>,
}

impl Connection {
    pub(super) fn new(
        handler: Arc<dyn InternalMemoryHandler>,
        local_node: NodeId,
        local_key: [u8; 32],
    ) -> Self {
        Self {
            handler,
            local_node,
            local_key,
            negotiated: Arc::default(),
            used: Arc::default(),
        }
    }

    fn authenticate(
        &self,
        probe: &Probe,
        request: &Request<Incoming>,
    ) -> Option<InternalMemoryAdmission> {
        InternalMemoryAdmission::authenticate(probe, request, &self.local_node, self.local_key)
    }

    pub(super) fn negotiate(
        &self,
        probe: &Probe,
        request: &Request<Incoming>,
        response: &mut Response<NodeBody>,
    ) {
        if !exact_header(request, CAPABILITY_HEADER, CAPABILITY)
            || request
                .headers()
                .contains_key(harw_protocol::internal_probe::peer_work::CAPABILITY_HEADER)
            || request
                .headers()
                .contains_key(harw_protocol::internal_probe::runtime::HEADER)
        {
            return;
        }
        let Some(proof) = self.authenticate(probe, request) else {
            return;
        };
        if self
            .negotiated
            .set((proof.node_id().clone(), proof.key_fingerprint()))
            .is_ok()
        {
            response
                .headers_mut()
                .insert(CAPABILITY_HEADER, HeaderValue::from_static(CAPABILITY));
        }
    }

    pub(super) async fn receive(
        &self,
        probe: &Probe,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        let denied = || reply(StatusCode::FORBIDDEN);
        let Some(proof) = self.authenticate(probe, &request) else {
            return denied();
        };
        if self.negotiated.get() != Some(&(proof.node_id().clone(), proof.key_fingerprint()))
            || self.used.swap(true, Ordering::AcqRel)
            || request.method() != Method::POST
            || request.uri().query().is_some()
            || !exact_header(&request, "content-type", MEDIA_TYPE)
            || request.headers().contains_key(header::UPGRADE)
            || request.headers().contains_key(header::CONTENT_ENCODING)
        {
            return denied();
        }
        let Ok(body) = Limited::new(request.into_body(), MAX_REQUEST)
            .collect()
            .await
        else {
            return denied();
        };
        if body.trailers().is_some() || !proof.is_live() {
            return denied();
        }
        let Ok(command) = serde_json::from_slice::<MemoryRead>(&body.to_bytes()) else {
            return denied();
        };
        if !command.valid() {
            return denied();
        }
        let (ready, body) = tokio::sync::oneshot::channel();
        let read = self.handler.read(
            proof.clone(),
            command.clone(),
            Box::new(move |page| {
                if !proof.is_live() || !page.current(&command) {
                    return false;
                }
                let Ok(bytes) = serde_json::to_vec(&page) else {
                    return false;
                };
                if bytes.len() > MAX_RESPONSE {
                    return false;
                }
                frame::publish(
                    bytes,
                    move || proof.is_live() && page.current(&command),
                    ready,
                )
            }),
        );
        // The publish callback runs on the source's blocking worker. When a
        // ready frame wins, dropping its JoinHandle detaches the worker. The
        // callback still owns its authority guards until poll_frame or abort.
        let body = tokio::select! {
            result = body => match result { Ok(value) => value, Err(_) => return denied() },
            () = read => return denied(),
        };
        let mut response = reply(StatusCode::OK);
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(MEDIA_TYPE));
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        *response.body_mut() = body;
        response
    }
}
