//! A bearer may only travel over an explicitly pinned and separately
//! negotiated DoD connection. Peer diagnostics never cross this boundary.

use super::{ConnectOptions, PortError, RequestEnvelope, features};
#[cfg(feature = "onion-files")]
use harw_protocol::dod::{WakeReply, WakeRequest};
#[cfg(feature = "onion-files")]
use zeroize::Zeroize;

pub(crate) fn requested(options: &ConnectOptions) -> bool {
    options
        .features
        .iter()
        .any(|name| name == features::DOD_WAKE_V1)
}

pub(crate) fn redact(error: PortError) -> PortError {
    PortError::from_code(error.code(), "DoD wake unavailable".into())
}

/// Keep the owned bearer covered across dialing, validation, cancellation
/// and an unpolled RPC. The WebSocket and TLS libraries own their wire buffers.
#[cfg(feature = "onion-files")]
pub struct GuardedWakeRequest(WakeRequest);

#[cfg(feature = "onion-files")]
impl GuardedWakeRequest {
    #[must_use]
    pub fn new(request: WakeRequest) -> Self {
        Self(request)
    }

    #[must_use]
    pub fn query(&self) -> &WakeRequest {
        &self.0
    }

    #[must_use]
    pub fn into_inner(mut self) -> WakeRequest {
        std::mem::replace(&mut self.0, WakeRequest::Inspect)
    }
}

#[cfg(feature = "onion-files")]
impl Drop for GuardedWakeRequest {
    fn drop(&mut self) {
        match &mut self.0 {
            WakeRequest::Inspect | WakeRequest::InspectStanding => {}
            WakeRequest::Register {
                token,
                expected_authority,
                ..
            }
            | WakeRequest::RegisterStanding {
                token,
                expected_authority,
                ..
            } => {
                token.zeroize();
                expected_authority.zeroize();
            }
            WakeRequest::Withdraw {
                expected_authority, ..
            } => expected_authority.zeroize(),
        }
    }
}

/// Protect the separate JSON copy while queued, including when a writer is
/// aborted before it receives the queued request.
pub(super) struct Outgoing(pub(super) RequestEnvelope);

impl Outgoing {
    pub(super) fn params_len(&self) -> Result<usize, PortError> {
        #[cfg(feature = "onion-files")]
        if self.0.method == super::METHOD_DOD_WAKE {
            let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(
                harw_protocol::dod::MAX_WAKE_MESSAGE_BYTES,
            ));
            serde_json::to_writer(&mut *buf, &self.0.params)
                .map_err(|_| PortError::Protocol("invalid DoD wake request".into()))?;
            return Ok(buf.len());
        }
        serde_json::to_vec(&self.0.params)
            .map(|bytes| bytes.len())
            .map_err(|error| PortError::Protocol(format!("encode params: {error}")))
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        #[cfg(feature = "onion-files")]
        if self.0.method == super::METHOD_DOD_WAKE {
            for name in ["token", "expected_authority"] {
                if let Some(serde_json::Value::String(value)) = self.0.params.get_mut(name) {
                    value.zeroize();
                }
            }
        }
    }
}

#[cfg(feature = "onion-files")]
pub(crate) struct WakeCall<'a> {
    slot: tokio::sync::MutexGuard<'a, Option<WakeReply>>,
    inspected: Option<WakeReply>,
}

#[cfg(feature = "onion-files")]
impl WakeCall<'_> {
    pub(crate) fn accept(
        mut self,
        query: &WakeRequest,
        reply: &WakeReply,
    ) -> Result<(), PortError> {
        reply.validate_for(query)?;
        if query.is_inspection() {
            *self.slot = Some(reply.clone());
        } else {
            let inspected = self.inspected.as_ref().ok_or(PortError::Revoked)?;
            reply.validate_change_after(inspected, query.registers())?;
        }
        Ok(())
    }
}

#[cfg(feature = "onion-files")]
impl super::RemoteConnection {
    pub(crate) fn wake_negotiated(&self) -> bool {
        self.authenticated_node().is_some()
            && self.authenticated_key.is_some_and(|pin| pin != [0; 32])
            && self.lifetime.is_some()
            && self.exact_hello_ack().is_some_and(|ack| {
                super::ClientChannel::Dod.negotiated_domain_method(super::METHOD_DOD_WAKE, ack)
            })
    }

    /// There is one outstanding observation across every port wrapping this
    /// socket. Every attempt consumes it, including a failed or cancelled write.
    /// Only a new, checked Inspect reply can populate the slot again.
    pub(crate) fn begin_wake(&self, query: &WakeRequest) -> Result<WakeCall<'_>, PortError> {
        let inspection = self
            .wake_inspection
            .as_deref()
            .filter(|_| {
                self.isolated_domain == Some(super::ClientChannel::Dod) && self.wake_negotiated()
            })
            .ok_or_else(|| PortError::Denied("DoD wake not negotiated".into()))?;
        self.require_live()?;
        let mut slot = inspection
            .try_lock()
            .map_err(|_| PortError::Busy("DoD wake request pending".into()))?;
        let inspected = slot.take();
        query.validate()?;
        if !query.is_inspection()
            && !inspected
                .as_ref()
                .is_some_and(|seen| query.matches_inspection(seen))
        {
            return Err(PortError::Denied(
                "Current DoD wake inspection required".into(),
            ));
        }
        Ok(WakeCall { slot, inspected })
    }
}
