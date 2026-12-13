//! Read-only recovery of one previously attempted Personal UIA submission.

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use harw_node_transport::NodeIdentity;
use harw_onion::OnionLocator;
use harw_protocol::PortError;
use harw_protocol::channel::{
    ASSISTANT_SUBMIT_STATUS_FEATURE, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
};
use harw_protocol::methods::METHOD_ASSISTANT_SUBMIT_STATUS;
use harw_protocol::uia::{
    AssistantInstanceRef, AssistantSubmitStatusReply, AssistantSubmitStatusRequest,
};
use harw_types::ContentDigest;

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub use harw_protocol::uia::AssistantSubmitStatus;

/// The authenticated local device key and the reviewed Client route authority.
/// A managed enrollment remains stable across its own signed locator changes.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct AssistantReceiptSource {
    device_node: String,
    device_key: ContentDigest,
    route: ReceiptRoute,
}

#[derive(Clone, Eq, PartialEq)]
enum ReceiptRoute {
    Pinned(ContentDigest),
    #[cfg(feature = "onion")]
    Managed(ContentDigest),
}

impl AssistantReceiptSource {
    pub(crate) fn pinned(local: &NodeIdentity, locator: &OnionLocator) -> Self {
        Self {
            device_node: local.node_id.as_str().to_owned(),
            device_key: ContentDigest::of(&local.public_key),
            route: ReceiptRoute::Pinned(ContentDigest::of(locator.to_string().as_bytes())),
        }
    }

    #[cfg(feature = "onion")]
    pub(crate) fn managed(node: &str, public_key: &[u8], enrollment: ContentDigest) -> Self {
        Self {
            device_node: node.to_owned(),
            device_key: ContentDigest::of(public_key),
            route: ReceiptRoute::Managed(enrollment),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            device_node: "fixture-device".to_owned(),
            device_key: ContentDigest::of(b"device fixture"),
            route: ReceiptRoute::Pinned(ContentDigest::of(b"route fixture")),
        }
    }
}

struct ReceiptBinding {
    source: AssistantReceiptSource,
    request: AssistantSubmitStatusRequest,
    attempted: bool,
}

struct ReceiptState {
    binding: Mutex<Option<ReceiptBinding>>,
    retired: ConnectCancellation,
}

/// Opaque read-only handle for one attempted submission. Clones share
/// invalidation. The handle contains no message text and has no replay API.
#[derive(Clone)]
pub struct AssistantSubmitReceiptHandle(Arc<ReceiptState>);

impl AssistantSubmitReceiptHandle {
    pub(crate) fn new(
        source: AssistantReceiptSource,
        instance: AssistantInstanceRef,
        config_revision: NonZeroU64,
        request_id: String,
    ) -> Self {
        Self(Arc::new(ReceiptState {
            binding: Mutex::new(Some(ReceiptBinding {
                source,
                request: AssistantSubmitStatusRequest { instance, config_revision, request_id },
                attempted: false,
            })),
            retired: ConnectCancellation::new(),
        }))
    }

    /// Cancel any lookup and remove the retained request identity from all
    /// clones. Use when the selected device, instance, or route is withdrawn.
    pub fn purge(&self) {
        self.0.retired.cancel();
        if let Ok(mut binding) = self.0.binding.lock() {
            *binding = None;
        }
    }

    /// Whether this retained handle has an attempted request to look up.
    #[must_use]
    pub fn is_recoverable(&self) -> bool {
        !self.0.retired.is_cancelled()
            && self.0.binding.lock().is_ok_and(|binding| {
                binding.as_ref().is_some_and(|binding| binding.attempted)
            })
    }

    pub(crate) async fn retired(&self) {
        self.0.retired.cancelled().await;
    }

    pub(crate) fn begin_attempt(&self) -> bool {
        let Ok(mut guard) = self.0.binding.lock() else {
            return false;
        };
        let Some(binding) = guard.as_mut() else { return false };
        if self.0.retired.is_cancelled() || binding.attempted {
            return false;
        }
        binding.attempted = true;
        true
    }

    pub(crate) fn purge_if_unsent(&self) {
        if !self.is_recoverable() {
            self.purge();
        }
    }

    fn query(
        &self,
        source: &AssistantReceiptSource,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
    ) -> Result<AssistantSubmitStatusRequest, PortError> {
        let guard = self.0.binding.lock().map_err(|_| receipt_unavailable())?;
        let binding = guard.as_ref().ok_or_else(receipt_unavailable)?;
        if &binding.source != source
            || &binding.request.instance != expected
            || binding.request.config_revision != config_revision
        {
            drop(guard);
            self.purge();
            return Err(receipt_unavailable());
        }
        if !binding.attempted || self.0.retired.is_cancelled() {
            return Err(receipt_unavailable());
        }
        Ok(binding.request.clone())
    }
}

/// One verified Assistant carrier that negotiated only the receipt read.
pub struct AssistantSubmitStatusConnection(AssistantPresentationConnection);

impl AssistantSubmitStatusConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self(channel)
    }

    /// Read the durable status of the original request. Unknown is
    /// inconclusive. This call cannot resubmit the message or run a turn.
    pub async fn lookup_receipt(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        receipt: &AssistantSubmitReceiptHandle,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitStatus, PortError> {
        let request = receipt.query(self.0.receipt_source(), expected, config_revision)?;
        if let Err(error) = self.0.require_target(expected) {
            return retire_on_refusal(receipt, error);
        }
        let result: Result<AssistantSubmitStatusReply, PortError> = tokio::select! {
            biased;
            () = receipt.retired() => return Err(receipt_unavailable()),
            reply = self.0.call_assistant(
                expected, METHOD_ASSISTANT_SUBMIT_STATUS, &request, cancellation,
            ) => reply,
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => return retire_on_refusal(receipt, error),
        };
        if reply.instance != request.instance || reply.config_revision != request.config_revision {
            receipt.purge();
            return Err(receipt_unavailable());
        }
        if reply.request_id != request.request_id || reply.validate().is_err() {
            return Err(PortError::Protocol("invalid Assistant submit receipt".into()));
        }
        receipt.query(self.0.receipt_source(), expected, config_revision)?;
        Ok(reply.status)
    }
}

fn retire_on_refusal<T>(
    receipt: &AssistantSubmitReceiptHandle,
    error: PortError,
) -> Result<T, PortError> {
    if matches!(error, PortError::Denied(_) | PortError::Revoked | PortError::NotFound) {
        receipt.purge();
    }
    Err(error)
}

fn receipt_unavailable() -> PortError {
    PortError::Denied("Assistant submit receipt is unavailable on this selection".into())
}

pub(crate) fn connect_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant submit status",
        ASSISTANT_SUBMIT_STATUS_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    )
}
