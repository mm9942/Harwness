//! Read-only personal assistant presentation over one authenticated Client
//! Onion channel. This handle cannot attach to or send messages to a session.

use std::num::NonZeroU64;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use harw_protocol::PortError;
use harw_protocol::channel::{
    ASSISTANT_ACTIVITY_FEATURE, ASSISTANT_DISCOVERY_FEATURE, ASSISTANT_HISTORICAL_RECEIPT_FEATURE,
    ASSISTANT_HISTORY_FEATURE, ASSISTANT_HISTORY_OBSERVATION_FEATURE,
    ASSISTANT_HISTORY_PART_FEATURE, ASSISTANT_HISTORY_V2_FEATURE,
    ASSISTANT_PERSONA_REVISION_FEATURE, ASSISTANT_PRESENTATION_FEATURE,
    ASSISTANT_SUBMIT_CANCEL_FEATURE, ASSISTANT_SUBMIT_FEATURE, ASSISTANT_SUBMIT_STATUS_FEATURE,
    ASSISTANT_SUBMIT_V2_FEATURE, ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE,
    AssistantPresentationRequest, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
};
use harw_protocol::methods::{METHOD_ASSISTANT_DISCOVERY, METHOD_ASSISTANT_PRESENTATION};
use harw_protocol::session_wire::{ClientCaps, HelloAck};
use harw_protocol::uia::{
    AssistantCapability, AssistantInstanceRef, AssistantPresentationSnapshot, AssistantScope,
    DiscoveryPage, DiscoveryRequest,
};
use harw_types::NodeId;
use serde::{Serialize, de::DeserializeOwned};

use crate::assistant_submit_receipt::AssistantReceiptSource;
use crate::{ConnectCancellation, ConnectOptions, RemoteConnection, conn::Effect};

const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// One verified Client Onion publication and its read-only presentation lane.
pub struct AssistantPresentationConnection {
    connection: Arc<RemoteConnection>,
    node: NodeId,
    key_fingerprint: [u8; 32],
    receipt_source: AssistantReceiptSource,
    discovery_scope: OnceLock<AssistantScope>,
    #[cfg(feature = "onion")]
    _managed: Option<ManagedVisit>,
}

#[cfg(feature = "onion")]
struct ManagedVisit {
    _lease: crate::channel_manager::UniqueChannelLease<RemoteConnection>,
    _owner: Arc<crate::rollover::MountedRollover>,
}

impl AssistantPresentationConnection {
    pub(crate) fn new(
        connection: RemoteConnection,
        node: NodeId,
        key_fingerprint: [u8; 32],
        receipt_source: AssistantReceiptSource,
    ) -> Self {
        Self {
            connection: Arc::new(connection),
            node,
            key_fingerprint,
            receipt_source,
            discovery_scope: OnceLock::new(),
            #[cfg(feature = "onion")]
            _managed: None,
        }
    }

    #[cfg(feature = "onion")]
    pub(crate) fn managed(
        connection: Arc<RemoteConnection>,
        node: NodeId,
        key_fingerprint: [u8; 32],
        receipt_source: AssistantReceiptSource,
        lease: crate::channel_manager::UniqueChannelLease<RemoteConnection>,
        owner: Arc<crate::rollover::MountedRollover>,
    ) -> Self {
        Self {
            connection,
            node,
            key_fingerprint,
            receipt_source,
            discovery_scope: OnceLock::new(),
            _managed: Some(ManagedVisit {
                _lease: lease,
                _owner: owner,
            }),
        }
    }

    /// Read one bounded page of the authenticated viewer's local assistants.
    /// No selected instance or claimed owner is sent. A presentation-only peer
    /// cannot serve this request. A page never authorizes chat or selects a row.
    pub async fn discover(
        &self,
        request: &DiscoveryRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<DiscoveryPage, PortError> {
        self.require_live()?;
        let ack = self.connection.hello_ack();
        if ack.granted != ClientCaps::OBSERVE
            || ack.host_epoch == 0
            || ack.features.as_slice()
                != [ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_DISCOVERY_FEATURE]
        {
            return Err(PortError::Denied("Assistant discovery unavailable".into()));
        }
        let page: DiscoveryPage = self
            .call_channel(
                METHOD_ASSISTANT_DISCOVERY,
                request,
                READ_TIMEOUT,
                cancellation,
            )
            .await?;
        validate_discovery(
            request,
            &page,
            &self.node,
            self.key_fingerprint,
            ack.host_epoch,
            &self.discovery_scope,
        )?;
        self.require_live()?;
        Ok(page)
    }

    /// Fetch one owner-selected presentation. Only the opaque instance ID is
    /// sent after the selected coordinator pin and authority epoch match.
    pub async fn presentation(
        &self,
        expected: &AssistantInstanceRef,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPresentationSnapshot, PortError> {
        let query = AssistantPresentationRequest {
            instance_id: expected.key.instance_id.clone(),
        };
        let snapshot = self
            .call_assistant(
                expected,
                METHOD_ASSISTANT_PRESENTATION,
                &query,
                cancellation,
            )
            .await?;
        validate_reply(expected, &snapshot)?;
        self.require_live()?;
        Ok(snapshot)
    }

    /// Obtain the locally held route/device binding after a live presentation.
    pub fn receipt_recovery_scope(
        &self,
    ) -> Result<crate::AssistantReceiptRecoveryScope, PortError> {
        self.require_live()?;
        Ok(crate::AssistantReceiptRecoveryScope::new(
            self.receipt_source.clone(),
        ))
    }

    pub(crate) async fn call_assistant<Q, R>(
        &self,
        expected: &AssistantInstanceRef,
        method: &'static str,
        query: &Q,
        cancellation: &ConnectCancellation,
    ) -> Result<R, PortError>
    where
        Q: Serialize,
        R: DeserializeOwned,
    {
        self.call_assistant_with_timeout(expected, method, query, READ_TIMEOUT, cancellation)
            .await
    }

    pub(crate) async fn call_assistant_with_timeout<Q, R>(
        &self,
        expected: &AssistantInstanceRef,
        method: &'static str,
        query: &Q,
        timeout: Duration,
        cancellation: &ConnectCancellation,
    ) -> Result<R, PortError>
    where
        Q: Serialize,
        R: DeserializeOwned,
    {
        self.require_target(expected)?;
        self.call_channel(method, query, timeout, cancellation)
            .await
    }

    pub(crate) async fn call_channel<Q: Serialize, R: DeserializeOwned>(
        &self,
        method: &'static str,
        query: &Q,
        timeout: Duration,
        cancellation: &ConnectCancellation,
    ) -> Result<R, PortError> {
        let call = self.connection.call(method, query, Effect::None);
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(PortError::Transport("Assistant request cancelled".into())),
            result = tokio::time::timeout(timeout, call) => {
                result.map_err(|_| PortError::Transport("Assistant request timed out".into()))?
            }
        };
        self.require_live()?;
        if cancellation.is_cancelled() {
            return Err(PortError::Transport("Assistant request cancelled".into()));
        }
        response
    }

    pub(crate) fn granted_caps(&self) -> ClientCaps {
        self.connection.hello_ack().granted
    }

    pub(crate) fn has_feature(&self, feature: &str) -> bool {
        self.connection
            .hello_ack()
            .features
            .iter()
            .any(|name| name == feature)
    }

    pub(crate) fn require_target(&self, expected: &AssistantInstanceRef) -> Result<(), PortError> {
        require_target(
            expected,
            &self.node,
            self.key_fingerprint,
            self.connection.hello_ack().host_epoch,
        )?;
        self.require_live()
    }

    pub(crate) fn coordinator_advanced(&self, previous: &AssistantInstanceRef) -> bool {
        previous.coordinator.node == self.node
            && previous.coordinator.key_fingerprint == self.key_fingerprint
            && self.coordinator_epoch() > previous.coordinator.epoch.get()
    }

    pub(crate) fn receipt_source(&self) -> &AssistantReceiptSource {
        &self.receipt_source
    }

    pub(crate) fn authenticated_node(&self) -> &NodeId {
        &self.node
    }

    pub(crate) fn retire(&self) {
        self.connection.abort_transport();
    }

    pub(crate) fn require_live(&self) -> Result<(), PortError> {
        let live = self.connection.require_live();
        if self.connection.peer_revoked() {
            return Err(PortError::Revoked);
        }
        live
    }

    /// Authority epoch reported by the pinned coordinator during negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.connection.hello_ack().host_epoch
    }

    /// Explicitly reauthorize a previously selected stable key after a restart.
    /// The new authenticated epoch must be strictly above the retained epoch,
    /// and the server must return that same owner and instance.
    pub async fn reauthorize_same_coordinator(
        &self,
        previous: &AssistantInstanceRef,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantPresentationSnapshot, PortError> {
        previous
            .validate()
            .map_err(|_| PortError::Protocol("invalid selected Assistant reference".into()))?;
        let epoch = NonZeroU64::new(self.coordinator_epoch())
            .filter(|epoch| *epoch > previous.coordinator.epoch)
            .ok_or_else(|| PortError::Denied("Assistant epoch did not advance".into()))?;
        let mut next = previous.clone();
        next.coordinator.epoch = epoch;
        // The exact lookup still verifies the previous node and pin before
        // sending the selected instance ID.
        self.presentation(&next, cancellation).await
    }
}

impl Drop for AssistantPresentationConnection {
    fn drop(&mut self) {
        self.retire();
    }
}

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = read_connect_options(
        "Harwness Assistant presentation",
        ASSISTANT_PRESENTATION_FEATURE,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
    );
    options.features.push(ASSISTANT_DISCOVERY_FEATURE.into());
    options
}

pub(crate) fn read_connect_options(
    label: &'static str,
    feature: &'static str,
    message_bytes: usize,
) -> ConnectOptions {
    let mut options = ConnectOptions::new(label);
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = vec![feature.into()];
    options.limits.max_message_bytes = message_bytes;
    options.limits.max_frame_bytes = message_bytes;
    options.limits.hello_timeout = Duration::from_secs(30);
    options.limits.max_in_flight = 1;
    options
}

pub(crate) fn negotiated_connection(
    connection: &RemoteConnection,
    offered: &ConnectOptions,
) -> bool {
    connection
        .exact_hello_ack()
        .is_some_and(|ack| negotiated(ack, offered))
}

pub(crate) fn negotiated(ack: &HelloAck, offered: &ConnectOptions) -> bool {
    // The live view has its own rule: the grant may be smaller than the request.
    if offered.features.as_slice() == [harw_protocol::channel::ASSISTANT_TURN_LIVE_FEATURE] {
        return crate::assistant_live::negotiated(ack, offered);
    }
    // So have the files: the server may offer fewer methods or only reading.
    if offered
        .features
        .first()
        .is_some_and(|feature| feature == harw_protocol::channel::ASSISTANT_ATTACHMENT_PUT_FEATURE)
    {
        return crate::assistant_conversation::attachments_negotiated(ack, offered);
    }
    let mut legacy_features = None;
    let mut without_observations = None;
    // The optional stop is always the last entry and extends any conversation
    // that an older server acknowledges without it.
    let (features, acknowledged) = match offered.features.as_slice() {
        [base @ .., cancel]
            if cancel == ASSISTANT_SUBMIT_CANCEL_FEATURE
                && (matches!(base, [history, submit, ..]
                    if history == ASSISTANT_HISTORY_FEATURE
                        && submit == ASSISTANT_SUBMIT_FEATURE)
                    || matches!(base, [_, history, submit]
                        if history == ASSISTANT_HISTORY_V2_FEATURE
                            && submit == ASSISTANT_SUBMIT_V2_FEATURE)) =>
        {
            let acknowledged = match ack.features.as_slice() {
                [rest @ .., last] if last == ASSISTANT_SUBMIT_CANCEL_FEATURE => rest,
                all => all,
            };
            (base, acknowledged)
        }
        all => (all, ack.features.as_slice()),
    };
    let required = match features {
        [base, extra]
            if base == harw_protocol::channel::ASSISTANT_SETUP_FEATURE
                && extra == harw_protocol::channel::ASSISTANT_SETUP_PROPOSAL_FEATURE =>
        {
            let minor = harw_protocol::channel::ASSISTANT_SETUP_PROPOSAL_MINOR;
            if !(1..=minor).contains(&ack.wire_minor)
                || (ack.features.len() > 1 && ack.wire_minor != minor)
            {
                return false;
            }
            legacy_features = Some(&features[..1]);
            ClientCaps::OBSERVE
        }
        [base, proposal, steps]
            if base == harw_protocol::channel::ASSISTANT_SETUP_FEATURE
                && proposal == harw_protocol::channel::ASSISTANT_SETUP_PROPOSAL_FEATURE
                && steps == harw_protocol::channel::ASSISTANT_SETUP_STEPS_FEATURE =>
        {
            let minor = harw_protocol::channel::ASSISTANT_SETUP_STEPS_MINOR;
            let exact = match ack.features.len() {
                0 | 1 => None,
                2 => Some(harw_protocol::channel::ASSISTANT_SETUP_PROPOSAL_MINOR),
                _ => Some(minor),
            };
            if !(1..=minor).contains(&ack.wire_minor)
                || exact.is_some_and(|exact| exact != ack.wire_minor)
            {
                return false;
            }
            legacy_features = Some(&features[..1]);
            without_observations = Some(&features[..2]);
            ClientCaps::OBSERVE
        }
        [base, extra]
            if base == harw_protocol::endpoint::FEATURE
                && extra == harw_protocol::endpoint::FEATURE_V2 =>
        {
            let minor = harw_protocol::endpoint::V2_MINOR;
            if !(1..=minor).contains(&ack.wire_minor)
                || (ack.features.len() > 1 && ack.wire_minor != minor)
            {
                return false;
            }
            legacy_features = Some(&features[..1]);
            ClientCaps::OBSERVE
        }
        [base, extra, release, rescan, broad]
            if base == harw_protocol::channel::ASSISTANT_MEMORY_FEATURE
                && extra == harw_protocol::channel::ASSISTANT_MEMORY_SPACES_FEATURE
                && release == harw_protocol::channel::ASSISTANT_MEMORY_RELEASE_FEATURE
                && rescan == harw_protocol::channel::ASSISTANT_MEMORY_RESCAN_FEATURE
                && broad == harw_protocol::channel::ASSISTANT_MEMORY_BROAD_RESCAN_FEATURE =>
        {
            use harw_protocol::channel::{
                ASSISTANT_MEMORY_BROAD_RESCAN_MINOR, ASSISTANT_MEMORY_RELEASE_MINOR,
                ASSISTANT_MEMORY_RESCAN_MINOR, ASSISTANT_MEMORY_SPACES_MINOR,
            };

            let minor = ack.wire_minor;
            let count = acknowledged.len();
            let version = match count {
                1 => (1..=ASSISTANT_MEMORY_BROAD_RESCAN_MINOR).contains(&minor),
                2 => minor == ASSISTANT_MEMORY_SPACES_MINOR,
                3 => minor == ASSISTANT_MEMORY_RELEASE_MINOR,
                4 => minor == ASSISTANT_MEMORY_RESCAN_MINOR,
                5 => minor == ASSISTANT_MEMORY_BROAD_RESCAN_MINOR,
                _ => false,
            };
            let required = crate::assistant_conversation::SUBMIT_CAPS;
            return version
                && acknowledged == &features[..count]
                && ack.host_epoch != 0
                && offered.requested_caps == Some(required)
                && ack.granted == required;
        }
        [feature]
            if feature == harw_protocol::channel::ASSISTANT_SETTINGS_FEATURE
                || feature == harw_protocol::channel::ASSISTANT_WORKBENCH_FEATURE
                || harw_protocol::channel::AssistantReview::from_feature(feature).is_some()
                || feature == harw_protocol::channel::ASSISTANT_LIFECYCLE_FEATURE =>
        {
            crate::assistant_conversation::SUBMIT_CAPS
        }
        [feature] if feature == harw_protocol::channel::ASSISTANT_CYCLE_START_FEATURE => {
            crate::assistant_cycle_start::START_CAPS
        }
        [feature]
            if feature == ASSISTANT_PRESENTATION_FEATURE
                || feature == harw_protocol::endpoint::FEATURE
                || feature == harw_protocol::endpoint::context::FEATURE
                || feature == ASSISTANT_ACTIVITY_FEATURE
                || feature == ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE
                || feature == harw_protocol::channel::ASSISTANT_INBOX_FEATURE
                || feature == harw_protocol::channel::ASSISTANT_PERMISSIONS_FEATURE
                || feature == harw_protocol::channel::ASSISTANT_SETUP_FEATURE
                || feature == ASSISTANT_PERSONA_REVISION_FEATURE
                || feature == ASSISTANT_HISTORY_FEATURE
                || feature == ASSISTANT_SUBMIT_STATUS_FEATURE =>
        {
            ClientCaps::OBSERVE
        }
        [base, extension]
            if (base == ASSISTANT_SUBMIT_STATUS_FEATURE
                && extension == ASSISTANT_HISTORICAL_RECEIPT_FEATURE)
                || (base == ASSISTANT_PRESENTATION_FEATURE
                    && extension == ASSISTANT_DISCOVERY_FEATURE)
                || (base == ASSISTANT_HISTORY_FEATURE
                    && extension == ASSISTANT_HISTORY_PART_FEATURE) =>
        {
            legacy_features = Some(&features[..1]);
            ClientCaps::OBSERVE
        }
        [history, submit]
            if history == ASSISTANT_HISTORY_FEATURE && submit == ASSISTANT_SUBMIT_FEATURE =>
        {
            crate::assistant_conversation::SUBMIT_CAPS
        }
        [history, part, observed]
            if history == ASSISTANT_HISTORY_FEATURE
                && part == ASSISTANT_HISTORY_PART_FEATURE
                && observed == ASSISTANT_HISTORY_OBSERVATION_FEATURE =>
        {
            legacy_features = Some(&features[..1]);
            without_observations = Some(&features[..2]);
            ClientCaps::OBSERVE
        }
        [history, submit, part, observed]
            if history == ASSISTANT_HISTORY_FEATURE
                && submit == ASSISTANT_SUBMIT_FEATURE
                && part == ASSISTANT_HISTORY_PART_FEATURE
                && observed == ASSISTANT_HISTORY_OBSERVATION_FEATURE =>
        {
            legacy_features = Some(&features[..2]);
            without_observations = Some(&features[..3]);
            crate::assistant_conversation::SUBMIT_CAPS
        }
        [history, submit, part]
            if history == ASSISTANT_HISTORY_FEATURE
                && submit == ASSISTANT_SUBMIT_FEATURE
                && part == ASSISTANT_HISTORY_PART_FEATURE =>
        {
            // Fragment reads are optional. Both original conversation
            // features and the exact submit capabilities remain mandatory.
            legacy_features = Some(&features[..2]);
            crate::assistant_conversation::SUBMIT_CAPS
        }
        [part, history, submit]
            if part == ASSISTANT_HISTORY_PART_FEATURE
                && history == ASSISTANT_HISTORY_V2_FEATURE
                && submit == ASSISTANT_SUBMIT_V2_FEATURE =>
        {
            // The server names the optional fragments first. Both methods of
            // the second version are mandatory, and none of the first counts.
            legacy_features = Some(&features[1..]);
            crate::assistant_conversation::SUBMIT_CAPS
        }
        _ => return false,
    };
    ack.host_epoch != 0
        && offered.requested_caps == Some(required)
        && ack.granted == required
        && (acknowledged == features
            || Some(acknowledged) == legacy_features
            || Some(acknowledged) == without_observations)
}

fn require_target(
    expected: &AssistantInstanceRef,
    node: &NodeId,
    key_fingerprint: [u8; 32],
    epoch: u64,
) -> Result<(), PortError> {
    expected
        .validate()
        .map_err(|_| PortError::Protocol("invalid selected Assistant reference".into()))?;
    if &expected.coordinator.node != node
        || expected.coordinator.key_fingerprint != key_fingerprint
        || expected.coordinator.epoch.get() != epoch
    {
        return Err(PortError::Denied(
            "selected Assistant coordinator changed".into(),
        ));
    }
    Ok(())
}

fn discover_only(row: &AssistantPresentationSnapshot) -> bool {
    row.capabilities.as_slice() == [AssistantCapability::Discover]
        && row.unread_count.is_none()
        && row.avatar.is_none()
}

fn validate_discovery(
    request: &DiscoveryRequest,
    page: &DiscoveryPage,
    node: &NodeId,
    key_fingerprint: [u8; 32],
    epoch: u64,
    owner: &OnceLock<AssistantScope>,
) -> Result<(), PortError> {
    let invalid = || PortError::Protocol("invalid Assistant discovery page".into());
    page.validate_for(request).map_err(|_| invalid())?;
    let Some(first) = page.entries.first() else {
        return Ok(());
    };
    let scope = &first.instance.key.scope;
    if &scope.issuer != node || scope.issuer_key_fingerprint != key_fingerprint {
        return Err(invalid());
    }
    for row in &page.entries {
        require_target(&row.instance, node, key_fingerprint, epoch)?;
        if &row.instance.key.scope != scope || !discover_only(row) || row.description.is_some() {
            return Err(invalid());
        }
    }
    // validate_for excludes duplicate keys. One scope also excludes a second
    // owner reusing a visible ID, including on later pages of this connection.
    // Bind only after the entire first non-empty page has passed validation.
    if owner.get_or_init(|| scope.clone()) != scope {
        return Err(PortError::Denied(
            "Assistant discovery owner changed".into(),
        ));
    }
    Ok(())
}

fn validate_reply(
    expected: &AssistantInstanceRef,
    result: &AssistantPresentationSnapshot,
) -> Result<(), PortError> {
    if &result.instance != expected || !discover_only(result) || result.validate().is_err() {
        return Err(PortError::Protocol("invalid Assistant presentation".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    mod discovery;
    mod persona_revision;
    mod setup;

    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::session_wire::{HelloParams, SESSION_WIRE_MINOR};
    use harw_protocol::uia::{
        AssistantAvailability, AssistantInstanceId, AssistantInstanceKey, CoordinatorRef,
        DefinitionRef,
    };
    use harw_session_ws::codec::{Inbound, decode, encode_response, ok_response};
    use harw_session_ws::{Role, WebSocketStream, WsLimits};
    use harw_types::{ContentDigest, TenantId};

    use super::*;

    fn snapshot() -> Result<AssistantPresentationSnapshot, Box<dyn std::error::Error>> {
        Ok(AssistantPresentationSnapshot {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    instance_id: AssistantInstanceId::parse("assistant-1")?,
                    scope: AssistantScope {
                        issuer: NodeId::try_from_str("issuer")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "owner".into(),
                    },
                },
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("coordinator")?,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::new(2).ok_or("test epoch")?,
                },
            },
            display_name: "Alice".into(),
            description: None,
            avatar: None,
            definition: DefinitionRef {
                id: "alice".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"alice"),
            },
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![AssistantCapability::Discover],
            unread_count: None,
        })
    }

    #[test]
    fn second_conversation_version_needs_both_methods_in_order() {
        use crate::assistant_conversation::SUBMIT_CAPS;

        let offered = crate::AssistantConversationV2Connection::connect_options();
        assert_eq!(
            offered.features,
            [
                ASSISTANT_HISTORY_PART_FEATURE,
                ASSISTANT_HISTORY_V2_FEATURE,
                ASSISTANT_SUBMIT_V2_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
            ]
        );
        let ack = |features: &[&str], granted| HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: features.iter().map(|name| (*name).to_owned()).collect(),
            host_epoch: 1,
            granted,
        };
        let (history, submit) = (ASSISTANT_HISTORY_V2_FEATURE, ASSISTANT_SUBMIT_V2_FEATURE);
        let (part, stop) = (
            ASSISTANT_HISTORY_PART_FEATURE,
            ASSISTANT_SUBMIT_CANCEL_FEATURE,
        );
        for accepted in [
            &[part, history, submit, stop][..],
            &[part, history, submit],
            &[history, submit, stop],
            &[history, submit],
        ] {
            assert!(negotiated(&ack(accepted, SUBMIT_CAPS), &offered));
            assert!(!negotiated(&ack(accepted, ClientCaps::OBSERVE), &offered));
        }
        for refused in [
            &[][..],
            &[history],
            &[submit],
            &[submit, history],
            &[stop, part, history, submit],
            &[history, submit, part],
            &[part, history],
            &[ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE],
            &[history, ASSISTANT_SUBMIT_FEATURE],
        ] {
            assert!(!negotiated(&ack(refused, SUBMIT_CAPS), &offered));
        }
        // The first version never accepts an acknowledgement of the second.
        let first = crate::assistant_conversation::connect_options();
        assert!(!negotiated(&ack(&[history, submit], SUBMIT_CAPS), &first));
    }

    #[tokio::test]
    async fn presentation_sends_only_selected_id_and_rejects_foreign_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = snapshot()?;
        let expected = snapshot.instance.clone();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (finish, held) = tokio::sync::oneshot::channel();
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let task = tokio::spawn(async move {
            let limits = WsLimits::default();
            let hello = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) = decode(hello, &limits).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            let params: HelloParams =
                serde_json::from_value(hello.params).map_err(|_| "hello params")?;
            assert_eq!(hello.method, harw_protocol::methods::METHOD_SESSION_HELLO);
            assert_eq!(
                params.features.as_slice(),
                [ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_DISCOVERY_FEATURE]
            );
            assert_eq!(params.requested_caps, Some(ClientCaps::OBSERVE));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![ASSISTANT_PRESENTATION_FEATURE.to_owned()],
                host_epoch: 2,
                granted: ClientCaps::OBSERVE,
            };
            assert!(negotiated(&ack, &connect_options()));
            let reply = ok_response(hello.id, serde_json::to_value(ack).map_err(|_| "ack")?);
            server
                .send(encode_response(&reply).map_err(|_| "encode hello ack")?)
                .await
                .map_err(|_| "send hello ack")?;

            let mut foreign = snapshot.clone();
            foreign.instance.key.scope.user_id = "another-owner".into();
            for presentation in [snapshot.clone(), foreign, snapshot] {
                let request = server
                    .next()
                    .await
                    .ok_or("missing read")?
                    .map_err(|_| "read query")?;
                let Inbound::Request(request) =
                    decode(request, &limits).map_err(|_| "decode query")?
                else {
                    return Err("expected presentation");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_PRESENTATION);
                assert_eq!(
                    request.params,
                    serde_json::json!({"instance_id": "assistant-1"})
                );
                let reply = ok_response(
                    request.id,
                    serde_json::to_value(presentation).map_err(|_| "encode presentation")?,
                );
                server
                    .send(encode_response(&reply).map_err(|_| "response")?)
                    .await
                    .map_err(|_| "send presentation")?;
            }
            held.await.map_err(|_| "client fixture ended")?;
            Ok::<_, &'static str>(())
        });

        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let options = connect_options();
        let node = expected.coordinator.node.clone();
        let connection = crate::conn::start(ws, &options, Some(node.clone()), false).await?;
        assert!(negotiated_connection(&connection, &options));
        let channel = AssistantPresentationConnection::new(
            connection,
            node,
            [2; 32],
            AssistantReceiptSource::fixture(),
        );
        let cancel = ConnectCancellation::new();
        // The server accepted only presentation. Discovery must fail locally,
        // leaving the first wire request for the explicit presentation below.
        assert!(matches!(
            channel
                .discover(&DiscoveryRequest::default(), &cancel)
                .await,
            Err(PortError::Denied(_))
        ));
        let mut wrong_epoch = expected.clone();
        wrong_epoch.coordinator.epoch = NonZeroU64::new(3).ok_or("test epoch")?;
        assert!(matches!(
            channel.presentation(&wrong_epoch, &cancel).await,
            Err(PortError::Denied(_))
        ));
        let answer = channel.presentation(&expected, &cancel).await?;
        assert!(answer.instance == expected);
        assert!(matches!(
            channel.presentation(&expected, &cancel).await,
            Err(PortError::Protocol(_))
        ));
        assert!(matches!(
            channel
                .reauthorize_same_coordinator(&wrong_epoch, &cancel)
                .await,
            Err(PortError::Denied(_))
        ));
        let mut previous = expected.clone();
        previous.coordinator.epoch = NonZeroU64::MIN;
        let refreshed = channel
            .reauthorize_same_coordinator(&previous, &cancel)
            .await?;
        assert!(refreshed.instance == expected);
        finish.send(()).map_err(|_| "server fixture ended")?;
        task.await??;
        Ok(())
    }
}
