//! No downgrade, redirect or implicit retry. A caller retains its reservation
//! after any error and reconciles the original ticket on the same service.

use std::time::Duration;

use harw_node_transport::{LocalNode, full_body, node_key_fingerprint};
use harw_onion::IsolationScope;
use harw_protocol::internal_probe::peer_work::{CAPABILITY_HEADER, Command, PATH, Receipt};
use http::{HeaderValue, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};

use super::{
    InternalProbeDialer, InternalProbeError, InternalProbeTarget, authenticate_transport,
    negotiate_probe,
};
use crate::ConnectCancellation;

/// Deliver one already reserved, exact command. `current` is sampled again
/// after Tor and service authentication, immediately before dispatch.
pub async fn deliver_peer_work(
    dialer: &InternalProbeDialer<'_>,
    target: &InternalProbeTarget,
    local: &LocalNode,
    command: &Command,
    timeout: Duration,
    cancellation: &ConnectCancellation,
    current: impl Fn() -> bool,
) -> Result<Receipt, InternalProbeError> {
    use InternalProbeError::{Authentication, Cancelled, Configuration, Response, Timeout};
    let wire = command.wire();
    let key = node_key_fingerprint(&local.identity.public_key).ok_or(Configuration)?;
    if local.node_id() == &target.node
        || key == target.fingerprint
        || timeout.is_zero()
        || timeout > Duration::from_secs(120)
        || !current()
        || !command.valid()
    {
        return Err(Configuration);
    }
    let frame = serde_json::to_vec(command).map_err(|_| Configuration)?;
    if frame.len() > wire.max_command() {
        return Err(Configuration);
    }
    let mut label = Vec::from(b"harw.agent-internal.peer-work/v1\0".as_slice());
    label.extend_from_slice(&key);
    label.extend_from_slice(&target.fingerprint);
    label.extend_from_slice(&target.locator.generation().get().to_be_bytes());
    label.extend_from_slice(command.ticket.operation.as_bytes());
    label.extend_from_slice(target.service.as_str().as_bytes());
    let scope = IsolationScope::from_label(&label).map_err(|_| Configuration)?;
    let request = Request::post(PATH)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, wire.media_type())
        .body(full_body(frame))
        .map_err(|_| Configuration)?;
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(Cancelled),
        result = tokio::time::timeout(timeout, async {
            let io = dialer.dial(target.locator.locator(), scope, timeout).await?;
            let mut transport = authenticate_transport(io, target, local).await?;
            negotiate_probe(&mut transport, target, Some((CAPABILITY_HEADER, wire.capability()))).await?;
            if crate::conn::verified_node_key(&transport, &target.node) != Some(target.fingerprint)
                || !current() || cancellation.is_cancelled()
            {
                return Err(Authentication);
            }
            let response = transport.send_request(request).await.map_err(|_| Response)?;
            if response.status() != StatusCode::OK
                || response.headers().get(header::CONTENT_TYPE) != Some(&HeaderValue::from_static(wire.media_type()))
                || response.headers().get_all(header::CONTENT_TYPE).iter().count() != 1
                || response.headers().contains_key(header::CONTENT_ENCODING)
            {
                return Err(Response);
            }
            let body = Limited::new(response.into_body(), wire.max_receipt()).collect().await.map_err(|_| Response)?;
            if body.trailers().is_some() || !current() {
                return Err(Response);
            }
            let receipt: Receipt = serde_json::from_slice(&body.to_bytes()).map_err(|_| Response)?;
            if !receipt.matches(command) {
                return Err(Response);
            }
            Ok(receipt)
        }) => result.map_err(|_| Timeout)?,
    }
}
