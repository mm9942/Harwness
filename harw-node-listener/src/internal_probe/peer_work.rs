//! One negotiated, bounded command per authenticated Internal connection.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_node_transport::{NodeBody, OwnerProcessChannelBinding, owner_process_channel_binding_of};
use harw_onion::OnionPublication;
use harw_protocol::internal_probe::peer_work::{CAPABILITY_HEADER, Command, Receipt, Wire};
use harw_types::NodeId;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use tokio::sync::watch;

use super::{PeerPolicy, Probe};

/// Created by the listener from the authenticated channel. A serialized
/// node, key or publication in application data cannot construct this proof.
#[derive(Clone)]
pub struct InternalPeerWorkAdmission {
    publication: OnionPublication,
    channel: OwnerProcessChannelBinding,
    draining: watch::Receiver<bool>,
    peers: Arc<PeerPolicy>,
    peer_key: [u8; 32],
    local_node: NodeId,
    local_key: [u8; 32],
}

impl InternalPeerWorkAdmission {
    pub(super) fn authenticate(
        probe: &Probe,
        request: &Request<Incoming>,
        local_node: &NodeId,
        local_key: [u8; 32],
    ) -> Option<Self> {
        if !probe.admitted(request) {
            return None;
        }
        let channel = owner_process_channel_binding_of(request)?;
        let admission = Self {
            publication: probe.publication.clone(),
            peer_key: channel.verified_peer_key_fingerprint()?,
            channel,
            draining: probe.draining.clone(),
            peers: probe.peers.clone(),
            local_node: local_node.clone(),
            local_key,
        };
        admission.is_live().then_some(admission)
    }

    pub fn publication(&self) -> &OnionPublication {
        &self.publication
    }

    pub fn node_id(&self) -> &NodeId {
        &self.channel.peer().node_id
    }

    pub fn key_fingerprint(&self) -> [u8; 32] {
        self.peer_key
    }

    pub fn local_node_id(&self) -> &NodeId {
        &self.local_node
    }

    pub fn local_key_fingerprint(&self) -> [u8; 32] {
        self.local_key
    }

    pub fn is_live(&self) -> bool {
        !*self.draining.borrow()
            && self.publication.is_live()
            && self.channel.is_live()
            && !self.channel.is_dialer()
            && self.peers.admits(self.node_id(), self.peer_key)
    }
}

/// The application resolves the authenticated service to an independently
/// approved recipient, grant, reservation and exact JobStore attempt.
pub trait InternalPeerWorkHandler: Send + Sync {
    fn handle(
        &self,
        admission: InternalPeerWorkAdmission,
        command: Command,
    ) -> Pin<Box<dyn Future<Output = Option<Receipt>> + Send + '_>>;
}

#[derive(Clone)]
pub(super) struct Connection {
    handler: Arc<dyn InternalPeerWorkHandler>,
    local_node: NodeId,
    local_key: [u8; 32],
    negotiated: Arc<OnceLock<(NodeId, [u8; 32], Wire)>>,
    used: Arc<AtomicBool>,
}

impl Connection {
    pub(super) fn new(
        handler: Arc<dyn InternalPeerWorkHandler>,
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
    ) -> Option<InternalPeerWorkAdmission> {
        InternalPeerWorkAdmission::authenticate(probe, request, &self.local_node, self.local_key)
    }

    pub(super) fn negotiate(
        &self,
        probe: &Probe,
        request: &Request<Incoming>,
        response: &mut Response<NodeBody>,
    ) -> bool {
        let Some(wire) = [Wire::TextReview, Wire::AssistantWork]
            .into_iter()
            .find(|wire| exact_header(request, CAPABILITY_HEADER, wire.capability()))
        else {
            return false;
        };
        let Some(admission) = self.authenticate(probe, request) else {
            return false;
        };
        if self
            .negotiated
            .set((admission.node_id().clone(), admission.peer_key, wire))
            .is_err()
        {
            return false;
        }
        response.headers_mut().insert(
            CAPABILITY_HEADER,
            HeaderValue::from_static(wire.capability()),
        );
        true
    }

    pub(super) async fn receive(
        &self,
        probe: &Probe,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        let Some(admission) = self.authenticate(probe, &request) else {
            return reply(StatusCode::FORBIDDEN);
        };
        let Some((node, key, wire)) = self.negotiated.get() else {
            return reply(StatusCode::FORBIDDEN);
        };
        if node != admission.node_id()
            || *key != admission.peer_key
            || self.used.swap(true, Ordering::AcqRel)
        {
            return reply(StatusCode::FORBIDDEN);
        }
        if request.method() != Method::POST
            || request.uri().query().is_some()
            || !exact_header(&request, "content-type", wire.media_type())
            || request.headers().contains_key(header::UPGRADE)
            || request.headers().contains_key(header::CONTENT_ENCODING)
        {
            return reply(StatusCode::BAD_REQUEST);
        }
        let Ok(body) = Limited::new(request.into_body(), wire.max_command())
            .collect()
            .await
        else {
            return reply(StatusCode::BAD_REQUEST);
        };
        if body.trailers().is_some() || !admission.is_live() {
            return reply(StatusCode::FORBIDDEN);
        }
        let Ok(command) = serde_json::from_slice::<Command>(&body.to_bytes()) else {
            return reply(StatusCode::BAD_REQUEST);
        };
        if command.wire() != *wire || !command.valid() {
            return reply(StatusCode::BAD_REQUEST);
        }
        let Some(receipt) = self
            .handler
            .handle(admission.clone(), command.clone())
            .await
        else {
            return reply(StatusCode::FORBIDDEN);
        };
        if !receipt.matches(&command) || !admission.is_live() {
            return reply(StatusCode::FORBIDDEN);
        }
        let Ok(bytes) = serde_json::to_vec(&receipt) else {
            return reply(StatusCode::SERVICE_UNAVAILABLE);
        };
        if bytes.len() > wire.max_receipt() {
            return reply(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut response = reply(StatusCode::OK);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(wire.media_type()),
        );
        *response.body_mut() = harw_node_transport::full_body(bytes::Bytes::from(bytes));
        response
    }
}

pub(super) fn exact_header(
    request: &Request<Incoming>,
    name: &'static str,
    value: &'static str,
) -> bool {
    let mut values = request.headers().get_all(name).iter();
    values.next() == Some(&HeaderValue::from_static(value)) && values.next().is_none()
}

pub(super) fn reply(status: StatusCode) -> Response<NodeBody> {
    let mut response = Response::new(harw_node_transport::empty_body());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
