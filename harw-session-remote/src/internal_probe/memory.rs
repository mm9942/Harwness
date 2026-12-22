//! Fetch exactly one independently approved source over a fresh, negotiated
//! Internal connection. No redirect, lookup by name, fallback or implicit retry.

use std::time::Duration;

use harw_node_transport::{LocalNode, full_body, node_key_fingerprint};
use harw_onion::IsolationScope;
use harw_protocol::internal_probe::memory::{
    CAPABILITY, CAPABILITY_HEADER, MAX_REQUEST, MAX_RESPONSE, MEDIA_TYPE, MemoryPage, MemoryRead,
    PATH,
};
use http::{HeaderValue, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};

use super::{
    InternalProbeDialer, InternalProbeError, InternalProbeTarget, authenticate_transport,
    negotiate_probe,
};
use crate::ConnectCancellation;

/// Callers revalidate the owner, expected digest, readership and processor
/// locally. The callback runs before dialing, before release and after fetch.
pub async fn read_memory(
    dialer: &InternalProbeDialer<'_>,
    target: &InternalProbeTarget,
    local: &LocalNode,
    command: &MemoryRead,
    timeout: Duration,
    cancellation: &ConnectCancellation,
    current: impl Fn() -> bool,
) -> Result<MemoryPage, InternalProbeError> {
    use InternalProbeError::{Authentication, Cancelled, Configuration, Response, Timeout};
    let key = node_key_fingerprint(&local.identity.public_key).ok_or(Configuration)?;
    if local.node_id() == &target.node
        || key == target.fingerprint
        || timeout.is_zero()
        || timeout > Duration::from_secs(60)
        || !command.valid()
        || !current()
    {
        return Err(Configuration);
    }
    let frame = serde_json::to_vec(command).map_err(|_| Configuration)?;
    if frame.len() > MAX_REQUEST {
        return Err(Configuration);
    }
    let mut label = Vec::from(b"harw.agent-internal.memory-read/v1\0".as_slice());
    label.extend_from_slice(&key);
    label.extend_from_slice(&target.fingerprint);
    label.extend_from_slice(&target.locator.generation().get().to_be_bytes());
    label.extend_from_slice(command.share.as_bytes());
    label.extend_from_slice(command.consumer.as_bytes());
    label.extend_from_slice(target.service.as_str().as_bytes());
    let scope = IsolationScope::from_label(&label).map_err(|_| Configuration)?;
    let request = Request::post(PATH)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, MEDIA_TYPE)
        .header(header::CACHE_CONTROL, "no-store")
        .body(full_body(frame))
        .map_err(|_| Configuration)?;
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(Cancelled),
        result = tokio::time::timeout(timeout, async {
            let io = dialer.dial(target.locator.locator(), scope, timeout).await?;
            let mut transport = authenticate_transport(io, target, local).await?;
            negotiate_probe(&mut transport, target, Some((CAPABILITY_HEADER, CAPABILITY))).await?;
            if crate::conn::verified_node_key(&transport, &target.node) != Some(target.fingerprint)
                || !current() || cancellation.is_cancelled()
            {
                return Err(Authentication);
            }
            let response = transport.send_request(request).await.map_err(|_| Response)?;
            if response.status() != StatusCode::OK
                || response.headers().get(header::CONTENT_TYPE) != Some(&HeaderValue::from_static(MEDIA_TYPE))
                || response.headers().get_all(header::CONTENT_TYPE).iter().count() != 1
                || response.headers().contains_key(header::CONTENT_ENCODING)
            {
                return Err(Response);
            }
            let body = Limited::new(response.into_body(), MAX_RESPONSE).collect().await.map_err(|_| Response)?;
            if body.trailers().is_some() || !current() || cancellation.is_cancelled() {
                return Err(Response);
            }
            let page: MemoryPage = serde_json::from_slice(&body.to_bytes()).map_err(|_| Response)?;
            if !page.current(command) {
                return Err(Response);
            }
            Ok(page)
        }) => result.map_err(|_| Timeout)?,
    }
}
