//! Read-only recovery of one previously attempted Personal UIA submission.

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use harw_node_transport::NodeIdentity;
use harw_onion::OnionLocator;
use harw_protocol::PortError;
use harw_protocol::channel::{
    ASSISTANT_HISTORICAL_RECEIPT_FEATURE, ASSISTANT_SUBMIT_STATUS_FEATURE,
    MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
};
use harw_protocol::methods::METHOD_ASSISTANT_SUBMIT_STATUS;
use harw_protocol::uia::{
    AssistantHistoricalReceiptWitness, AssistantInstanceRef, AssistantOwnerWorkReference,
    AssistantSubmitStatusReply, AssistantSubmitStatusRequest,
};
use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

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

    fn recovery_digest(&self) -> ContentDigest {
        let (kind, route) = match &self.route {
            ReceiptRoute::Pinned(route) => (b"pinned".as_slice(), route),
            #[cfg(feature = "onion")]
            ReceiptRoute::Managed(route) => (b"managed".as_slice(), route),
        };
        let mut bytes = b"harw.assistant.receipt-recovery-source/v1\0".to_vec();
        for field in [
            self.device_node.as_bytes(),
            self.device_key.as_bytes(),
            kind,
            route.as_bytes(),
        ] {
            bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
            bytes.extend_from_slice(field);
        }
        ContentDigest::of(&bytes)
    }
}

/// Exact locally held device and reviewed route from an authenticated visit.
/// A recovered receipt still requires an independent live status visit.
#[derive(Clone)]
pub struct AssistantReceiptRecoveryScope(AssistantReceiptSource);

const RECOVERY_VERSION: u8 = 1;
const MAX_RECOVERY_BYTES: usize = 2048;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryCheckpoint {
    version: u8,
    source: ContentDigest,
    request: AssistantSubmitStatusRequest,
    text_digest: ContentDigest,
}

impl AssistantReceiptRecoveryScope {
    pub const MAX_CHECKPOINT_BYTES: usize = MAX_RECOVERY_BYTES;

    pub(crate) fn new(source: AssistantReceiptSource) -> Self {
        Self(source)
    }

    /// Opaque identifier of the exact device and route. Contains no key bytes.
    #[must_use]
    pub fn binding_digest(&self) -> ContentDigest {
        self.0.recovery_digest()
    }

    /// Restore a status-only handle from a trusted platform-local checkpoint.
    /// The caller must have freshly verified this selection. The new handle
    /// cannot authorize initiating a turn or exporting a work reference.
    pub fn restore(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        bytes: &[u8],
    ) -> Result<AssistantSubmitReceiptHandle, PortError> {
        self.restore_inner(expected, config_revision, bytes, false)
    }

    /// Convert a trusted local checkpoint into a lookup-only handle after the
    /// caller independently verifies the same configuration at a newer epoch.
    /// The original request identity and digest stay immutable.
    pub fn restore_after_reselection(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        bytes: &[u8],
    ) -> Result<AssistantSubmitReceiptHandle, PortError> {
        self.restore_inner(expected, config_revision, bytes, true)
    }

    fn restore_inner(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        bytes: &[u8],
        historical: bool,
    ) -> Result<AssistantSubmitReceiptHandle, PortError> {
        if bytes.is_empty() || bytes.len() > MAX_RECOVERY_BYTES {
            return Err(invalid_receipt());
        }
        let checkpoint: RecoveryCheckpoint =
            serde_json::from_slice(bytes).map_err(|_| invalid_receipt())?;
        checkpoint
            .request
            .validate()
            .map_err(|_| invalid_receipt())?;
        let original = &checkpoint.request.instance;
        let selection_matches = if historical {
            original.key == expected.key
                && original.coordinator.node == expected.coordinator.node
                && original.coordinator.key_fingerprint == expected.coordinator.key_fingerprint
                && original.coordinator.epoch < expected.coordinator.epoch
        } else {
            original == expected
        };
        if checkpoint.version != RECOVERY_VERSION
            || checkpoint.source != self.binding_digest()
            || !selection_matches
            || checkpoint.request.historical.is_some()
            || checkpoint.request.config_revision != config_revision
        {
            return Err(receipt_unavailable());
        }
        Ok(AssistantSubmitReceiptHandle(Arc::new(ReceiptState {
            binding: Mutex::new(Some(ReceiptBinding {
                source: self.0.clone(),
                request: checkpoint.request,
                text_digest: checkpoint.text_digest,
                attempted: true,
                lookup_only: true,
                historical_target: historical.then(|| expected.clone()),
                completion: None,
            })),
            retired: ConnectCancellation::new(),
        })))
    }
}

struct ReceiptBinding {
    source: AssistantReceiptSource,
    request: AssistantSubmitStatusRequest,
    text_digest: ContentDigest,
    attempted: bool,
    lookup_only: bool,
    historical_target: Option<AssistantInstanceRef>,
    completion: Option<(ItemId, ItemId)>,
}

impl ReceiptBinding {
    fn lookup_target(&self) -> &AssistantInstanceRef {
        self.historical_target
            .as_ref()
            .unwrap_or(&self.request.instance)
    }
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
        text_digest: ContentDigest,
    ) -> Self {
        Self(Arc::new(ReceiptState {
            binding: Mutex::new(Some(ReceiptBinding {
                source,
                request: AssistantSubmitStatusRequest {
                    instance,
                    config_revision,
                    request_id,
                    historical: None,
                },
                text_digest,
                attempted: false,
                lookup_only: false,
                historical_target: None,
                completion: None,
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
            && self
                .0
                .binding
                .lock()
                .is_ok_and(|binding| binding.as_ref().is_some_and(|binding| binding.attempted))
    }

    /// Encode the exact prepared or attempted identity before platform
    /// dispatch. A crash before any send can leave an inconclusive lookup.
    /// The caller must protect these bytes with platform-local encryption.
    pub fn encode_recovery_checkpoint(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        source: ContentDigest,
    ) -> Result<Vec<u8>, PortError> {
        let guard = self.0.binding.lock().map_err(|_| receipt_unavailable())?;
        let binding = guard.as_ref().ok_or_else(receipt_unavailable)?;
        if self.0.retired.is_cancelled()
            || binding.source.recovery_digest() != source
            || binding.lookup_target() != expected
            || binding.request.config_revision != config_revision
        {
            return Err(receipt_unavailable());
        }
        binding.request.validate().map_err(|_| invalid_receipt())?;
        let bytes = serde_json::to_vec(&RecoveryCheckpoint {
            version: RECOVERY_VERSION,
            source,
            request: binding.request.clone(),
            text_digest: binding.text_digest,
        })
        .map_err(|_| invalid_receipt())?;
        if bytes.len() > MAX_RECOVERY_BYTES {
            return Err(invalid_receipt());
        }
        Ok(bytes)
    }

    /// Whether this live handle has a correlated, completed receipt available
    /// for an explicit export. This does not read or encode its metadata.
    #[must_use]
    pub fn has_owner_work_reference(&self) -> bool {
        self.0.binding.lock().is_ok_and(|binding| {
            !self.0.retired.is_cancelled()
                && binding
                    .as_ref()
                    .is_some_and(|binding| !binding.lookup_only && binding.completion.is_some())
        })
    }

    /// Retrieve the reference for an explicit owner-reviewed export. The
    /// destination must independently verify it against the durable receipt.
    /// # Errors
    /// Refuses unconfirmed, unsent, purged, or malformed receipts.
    pub fn export_owner_work_reference(&self) -> Result<AssistantOwnerWorkReference, PortError> {
        self.owner_work_reference_for(None)
    }

    pub(crate) fn owner_work_reference_for(
        &self,
        source: Option<&AssistantReceiptSource>,
    ) -> Result<AssistantOwnerWorkReference, PortError> {
        let guard = self.0.binding.lock().map_err(|_| receipt_unavailable())?;
        let binding = guard.as_ref().ok_or_else(receipt_unavailable)?;
        let (user_message, assistant_message) = binding
            .completion
            .as_ref()
            .ok_or_else(receipt_unavailable)?;
        if self.0.retired.is_cancelled()
            || binding.lookup_only
            || source.is_some_and(|expected| &binding.source != expected)
        {
            return Err(receipt_unavailable());
        }
        let reference = AssistantOwnerWorkReference {
            version: AssistantOwnerWorkReference::VERSION,
            instance: binding.request.instance.clone(),
            config_revision: binding.request.config_revision,
            client_request_id: ItemId::try_from_str(&binding.request.request_id)
                .map_err(|_| invalid_receipt())?,
            user_message: user_message.clone(),
            assistant_message: assistant_message.clone(),
            text_digest: binding.text_digest,
        };
        reference.validate().map_err(|_| invalid_receipt())?;
        Ok(reference)
    }

    pub(crate) fn confirm_completion(
        &self,
        user_message: &ItemId,
        assistant_message: &ItemId,
    ) -> Result<(), PortError> {
        let mut guard = self.0.binding.lock().map_err(|_| receipt_unavailable())?;
        let binding = guard.as_mut().ok_or_else(receipt_unavailable)?;
        if !binding.attempted || self.0.retired.is_cancelled() {
            return Err(receipt_unavailable());
        }
        if let Some((user, assistant)) = binding.completion.as_ref() {
            if user != user_message || assistant != assistant_message {
                *guard = None;
                self.0.retired.cancel();
                return Err(invalid_receipt());
            }
        } else {
            binding.completion = Some((user_message.clone(), assistant_message.clone()));
        }
        Ok(())
    }

    pub(crate) async fn retired(&self) {
        self.0.retired.cancelled().await;
    }

    pub(crate) fn begin_attempt(&self) -> bool {
        let Ok(mut guard) = self.0.binding.lock() else {
            return false;
        };
        let Some(binding) = guard.as_mut() else {
            return false;
        };
        if self.0.retired.is_cancelled() || binding.attempted || binding.lookup_only {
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
            || binding.lookup_target() != expected
            || binding.request.config_revision != config_revision
        {
            drop(guard);
            self.purge();
            return Err(receipt_unavailable());
        }
        if !binding.attempted || self.0.retired.is_cancelled() {
            return Err(receipt_unavailable());
        }
        let mut request = binding.request.clone();
        if let Some(target) = &binding.historical_target {
            request.historical = Some(AssistantHistoricalReceiptWitness {
                original_epoch: request.instance.coordinator.epoch,
                text_digest: binding.text_digest,
            });
            request.instance = target.clone();
        }
        Ok(request)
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
        if self.0.coordinator_advanced(expected) {
            // A live successor at the same pin cannot read this old handle
            // until the user explicitly reauthorizes the selection. Keep the
            // original request available for that lookup-only conversion.
            if let Err(error) = self.0.require_live() {
                return retire_on_refusal(receipt, error);
            }
            return Err(PortError::Denied(
                "Verify the saved Assistant selection again".into(),
            ));
        }
        if let Err(error) = self.0.require_target(expected) {
            return retire_on_refusal(receipt, error);
        }
        if request.historical.is_some() && !self.0.has_feature(ASSISTANT_HISTORICAL_RECEIPT_FEATURE)
        {
            return Err(receipt_unavailable());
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
            return Err(invalid_receipt());
        }
        receipt.query(self.0.receipt_source(), expected, config_revision)?;
        if let AssistantSubmitStatus::Completed {
            user_message,
            assistant_message,
        } = &reply.status
        {
            receipt.confirm_completion(user_message, assistant_message)?;
        }
        Ok(reply.status)
    }
}

fn retire_on_refusal<T>(
    receipt: &AssistantSubmitReceiptHandle,
    error: PortError,
) -> Result<T, PortError> {
    if matches!(
        error,
        PortError::Denied(_) | PortError::Revoked | PortError::NotFound
    ) {
        receipt.purge();
    }
    Err(error)
}

fn receipt_unavailable() -> PortError {
    PortError::Denied("Assistant submit receipt is unavailable on this selection".into())
}

fn invalid_receipt() -> PortError {
    PortError::Protocol("invalid Assistant submit receipt".into())
}

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant submit status",
        ASSISTANT_SUBMIT_STATUS_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    );
    options
        .features
        .push(ASSISTANT_HISTORICAL_RECEIPT_FEATURE.into());
    options
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::{
        methods::METHOD_SESSION_HELLO,
        session_wire::{ClientCaps, HelloAck, SESSION_WIRE_MINOR},
        uia::{AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef},
    };
    use harw_session_ws::{
        Role, WebSocketStream, WsLimits,
        codec::{Inbound, decode, encode_response, ok_response},
    };
    use harw_types::{NodeId, TenantId};

    use super::*;

    #[test]
    fn historical_receipts_require_the_optional_feature_on_an_observe_only_link() {
        let options = connect_options();
        let mut ack = HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: vec![ASSISTANT_SUBMIT_STATUS_FEATURE.into()],
            host_epoch: 2,
            granted: ClientCaps::OBSERVE,
        };
        // Same-epoch status remains available on existing servers.
        assert!(assistant_presentation::negotiated(&ack, &options));
        ack.features
            .push(ASSISTANT_HISTORICAL_RECEIPT_FEATURE.into());
        assert!(assistant_presentation::negotiated(&ack, &options));
        ack.granted.steer = true;
        assert!(!assistant_presentation::negotiated(&ack, &options));
        ack.granted = ClientCaps::OBSERVE;
        ack.features.reverse();
        assert!(!assistant_presentation::negotiated(&ack, &options));
        ack.features.pop();
        assert!(!assistant_presentation::negotiated(&ack, &options));
    }

    #[tokio::test]
    async fn historical_lookup_sends_no_request_to_a_legacy_status_peer()
    -> Result<(), Box<dyn std::error::Error>> {
        historical_status_peer(false).await
    }

    #[tokio::test]
    async fn historical_lookup_only_sends_exact_status_witness_to_a_current_peer()
    -> Result<(), Box<dyn std::error::Error>> {
        historical_status_peer(true).await
    }

    async fn historical_status_peer(supported: bool) -> Result<(), Box<dyn std::error::Error>> {
        let host = NodeId::try_from_str("fixture-host")?;
        let original = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: host.clone(),
                    issuer_key_fingerprint: [2; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "fixture-owner".into(),
                },
                instance_id: AssistantInstanceId::parse("fixture-assistant")?,
            },
            coordinator: CoordinatorRef {
                node: host.clone(),
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let revision = NonZeroU64::MIN;
        let mut current = original.clone();
        current.coordinator.epoch = revision.checked_add(1).ok_or("restarted epoch")?;
        let epoch = current.coordinator.epoch.get();
        let source = AssistantReceiptSource::fixture();
        let scope = AssistantReceiptRecoveryScope::new(source.clone());
        let request_id = "exact-fixture-request";
        let digest = ContentDigest::of(b"sealed local message");
        let original_handle = AssistantSubmitReceiptHandle::new(
            source.clone(),
            original.clone(),
            revision,
            request_id.to_owned(),
            digest,
        );
        let checkpoint = original_handle.encode_recovery_checkpoint(
            &original,
            revision,
            scope.binding_digest(),
        )?;
        let historical = scope.restore_after_reselection(&current, revision, &checkpoint)?;
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (finished, checked) = tokio::sync::oneshot::channel::<()>();
        let expected = current.clone();
        let peer = tokio::spawn(async move {
            let mut socket = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
            let raw = socket
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) =
                decode(raw, &WsLimits::default()).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            assert_eq!(hello.method, METHOD_SESSION_HELLO);
            let mut features = vec![ASSISTANT_SUBMIT_STATUS_FEATURE.into()];
            if supported {
                features.push(ASSISTANT_HISTORICAL_RECEIPT_FEATURE.into());
            }
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features,
                host_epoch: epoch,
                granted: ClientCaps::OBSERVE,
            };
            let response = ok_response(
                hello.id,
                serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
            );
            socket
                .send(encode_response(&response).map_err(|_| "encode response")?)
                .await
                .map_err(|_| "send hello ack")?;
            if supported {
                let raw = socket
                    .next()
                    .await
                    .ok_or("missing status")?
                    .map_err(|_| "read status")?;
                let Inbound::Request(status) =
                    decode(raw, &WsLimits::default()).map_err(|_| "decode status")?
                else {
                    return Err("expected status");
                };
                assert_eq!(status.method, METHOD_ASSISTANT_SUBMIT_STATUS);
                let request: AssistantSubmitStatusRequest =
                    serde_json::from_value(status.params)
                        .map_err(|_| "decode historical witness")?;
                assert!(request.instance == expected);
                assert_eq!(request.config_revision, revision);
                assert_eq!(request.request_id, request_id);
                let witness = request.historical.ok_or("missing historical witness")?;
                assert_eq!(witness.original_epoch, NonZeroU64::MIN);
                assert_eq!(witness.text_digest, digest);
                let result = AssistantSubmitStatusReply {
                    instance: request.instance,
                    config_revision: revision,
                    request_id: request.request_id,
                    status: AssistantSubmitStatus::Completed {
                        user_message: ItemId::from_str("fixture-user-message"),
                        assistant_message: ItemId::from_str("fixture-assistant-message"),
                    },
                };
                let response = ok_response(
                    status.id,
                    serde_json::to_value(result).map_err(|_| "encode status")?,
                );
                socket
                    .send(encode_response(&response).map_err(|_| "encode response")?)
                    .await
                    .map_err(|_| "send status")?;
            }
            tokio::select! {
                biased;
                _frame = socket.next() => Err("unexpected frame during historical lookup"),
                done = checked => done.map_err(|_| "missing historical lookup assertion"),
            }
        });
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let remote = crate::conn::start(ws, &connect_options(), Some(host.clone()), false).await?;
        let presentation = AssistantPresentationConnection::new(remote, host, [2; 32], source);
        let connection = AssistantSubmitStatusConnection::new(presentation);
        let cancellation = ConnectCancellation::new();
        let reply = connection
            .lookup_receipt(&current, revision, &historical, &cancellation)
            .await;
        if supported {
            assert!(
                matches!(reply?, AssistantSubmitStatus::Completed { user_message, assistant_message }
                if user_message.as_str() == "fixture-user-message"
                    && assistant_message.as_str() == "fixture-assistant-message")
            );
        } else {
            assert!(matches!(reply, Err(PortError::Denied(_))));
        }
        assert!(historical.is_recoverable());
        assert!(!historical.has_owner_work_reference());
        assert!(!historical.begin_attempt());
        finished.send(()).map_err(|_| "legacy peer exited early")?;
        peer.await??;
        Ok(())
    }

    #[tokio::test]
    async fn lookup_only_exports_correlated_durable_completion()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = NodeId::try_from_str("fixture-host")?;
        let expected = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: host.clone(),
                    issuer_key_fingerprint: [2; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "fixture-owner".into(),
                },
                instance_id: AssistantInstanceId::parse("fixture-assistant")?,
            },
            coordinator: CoordinatorRef {
                node: host.clone(),
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let revision = NonZeroU64::MIN;
        let request_id = "fixture-request".to_owned();
        let digest = ContentDigest::of(b"exact original bytes");
        let source = AssistantReceiptSource::fixture();
        let receipt = AssistantSubmitReceiptHandle::new(
            source.clone(),
            expected.clone(),
            revision,
            request_id.clone(),
            digest,
        );
        let recovery = AssistantReceiptRecoveryScope::new(source.clone());
        assert!(!receipt.is_recoverable());
        let checkpoint =
            receipt.encode_recovery_checkpoint(&expected, revision, recovery.binding_digest())?;
        assert!(!String::from_utf8_lossy(&checkpoint).contains("exact original bytes"));
        let restored = recovery.restore(&expected, revision, &checkpoint)?;
        assert!(restored.is_recoverable());
        assert!(!restored.begin_attempt());
        assert_eq!(
            restored.query(&source, &expected, revision)?.request_id,
            request_id
        );
        restored.confirm_completion(
            &ItemId::try_from_str("restored-user")?,
            &ItemId::try_from_str("restored-assistant")?,
        )?;
        assert!(!restored.has_owner_work_reference());
        assert!(restored.export_owner_work_reference().is_err());
        assert!(
            recovery
                .restore(&expected, revision, &vec![b' '; MAX_RECOVERY_BYTES + 1])
                .is_err()
        );
        let mut wrong_source = source.clone();
        wrong_source.device_key = ContentDigest::of(b"another device");
        assert!(
            AssistantReceiptRecoveryScope::new(wrong_source)
                .restore(&expected, revision, &checkpoint)
                .is_err()
        );
        let mut wrong_epoch = expected.clone();
        wrong_epoch.coordinator.epoch = revision.checked_add(1).ok_or("missing next epoch")?;
        assert!(
            recovery
                .restore(&wrong_epoch, revision, &checkpoint)
                .is_err()
        );
        let historical = recovery.restore_after_reselection(&wrong_epoch, revision, &checkpoint)?;
        assert!(!historical.begin_attempt());
        let query = historical.query(&source, &wrong_epoch, revision)?;
        assert!(query.instance == wrong_epoch);
        assert_eq!(query.request_id, request_id);
        let witness = query.historical.ok_or("missing historical witness")?;
        assert_eq!(witness.original_epoch, expected.coordinator.epoch);
        assert_eq!(witness.text_digest, digest);
        let resealed = historical.encode_recovery_checkpoint(
            &wrong_epoch,
            revision,
            recovery.binding_digest(),
        )?;
        assert_eq!(resealed, checkpoint);
        historical.confirm_completion(
            &ItemId::try_from_str("restored-user")?,
            &ItemId::try_from_str("restored-assistant")?,
        )?;
        assert!(!historical.has_owner_work_reference());
        assert!(historical.export_owner_work_reference().is_err());
        let mut new_pin = wrong_epoch;
        new_pin.coordinator.key_fingerprint = [3; 32];
        assert!(
            recovery
                .restore_after_reselection(&new_pin, revision, &checkpoint)
                .is_err()
        );

        restored.purge();
        assert!(
            restored
                .encode_recovery_checkpoint(&expected, revision, recovery.binding_digest())
                .is_err()
        );
        assert!(receipt.begin_attempt());
        let selected = expected.clone();
        let original_id = request_id.clone();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (finish, held) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut socket = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
            let limits = WsLimits::default();
            let raw = socket
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) = decode(raw, &limits).map_err(|_| "decode hello")? else {
                return Err("expected hello");
            };
            assert_eq!(hello.method, METHOD_SESSION_HELLO);
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![ASSISTANT_SUBMIT_STATUS_FEATURE.into()],
                host_epoch: 1,
                granted: ClientCaps::OBSERVE,
            };
            let reply = ok_response(
                hello.id,
                serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
            );
            socket
                .send(encode_response(&reply).map_err(|_| "encode response")?)
                .await
                .map_err(|_| "send hello ack")?;

            for attempt in 0..4 {
                let raw = socket
                    .next()
                    .await
                    .ok_or("missing lookup")?
                    .map_err(|_| "read lookup")?;
                let Inbound::Request(lookup) = decode(raw, &limits).map_err(|_| "decode lookup")?
                else {
                    return Err("expected lookup");
                };
                assert_eq!(lookup.method, METHOD_ASSISTANT_SUBMIT_STATUS);
                let query: AssistantSubmitStatusRequest =
                    serde_json::from_value(lookup.params).map_err(|_| "lookup parameters")?;
                assert!(query.instance == selected);
                assert!(
                    query.historical.is_none(),
                    "legacy status cannot receive the witness"
                );
                assert_eq!(query.config_revision, revision);
                assert_eq!(query.request_id, original_id);
                let assistant_id = if attempt == 3 {
                    "different-assistant"
                } else {
                    "fixture-answer"
                };
                let status = if attempt == 0 {
                    AssistantSubmitStatus::Unknown
                } else {
                    AssistantSubmitStatus::Completed {
                        user_message: ItemId::from_str("fixture-task"),
                        assistant_message: ItemId::from_str(assistant_id),
                    }
                };
                let reply = AssistantSubmitStatusReply {
                    instance: selected.clone(),
                    config_revision: revision,
                    request_id: if attempt == 1 {
                        "wrong-request".into()
                    } else {
                        original_id.clone()
                    },
                    status,
                };
                let reply = ok_response(
                    lookup.id,
                    serde_json::to_value(reply).map_err(|_| "encode status")?,
                );
                socket
                    .send(encode_response(&reply).map_err(|_| "encode response")?)
                    .await
                    .map_err(|_| "send reply")?;
            }
            held.await.map_err(|_| "client fixture ended")?;
            Ok::<_, &'static str>(())
        });

        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let remote = crate::conn::start(ws, &connect_options(), Some(host.clone()), false).await?;
        let connection = AssistantSubmitStatusConnection::new(
            AssistantPresentationConnection::new(remote, host, [2; 32], source),
        );
        let cancellation = ConnectCancellation::new();
        let lookup = || connection.lookup_receipt(&expected, revision, &receipt, &cancellation);

        let process_recovered = recovery.restore(&expected, revision, &checkpoint)?;
        assert!(matches!(
            connection
                .lookup_receipt(&expected, revision, &process_recovered, &cancellation)
                .await?,
            AssistantSubmitStatus::Unknown,
        ));
        assert!(!process_recovered.has_owner_work_reference());
        assert!(!receipt.has_owner_work_reference());
        assert!(lookup().await.is_err());
        assert!(!receipt.has_owner_work_reference());
        assert!(matches!(
            lookup().await?,
            AssistantSubmitStatus::Completed { .. }
        ));
        let reference = receipt.export_owner_work_reference()?;
        assert_eq!(reference.client_request_id.as_str(), request_id);
        assert_eq!(reference.assistant_message.as_str(), "fixture-answer");
        assert_eq!(reference.text_digest, digest);
        assert!(lookup().await.is_err());
        assert!(receipt.export_owner_work_reference().is_err());
        finish.send(()).map_err(|_| "server fixture ended")?;
        peer.await??;
        Ok(())
    }
}
