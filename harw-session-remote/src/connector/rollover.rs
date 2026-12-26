//! Managed Arti carrier for an independently enrolled locator authority.

use std::fs::File;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};

use harw_node_transport::{HandshakeError, TransportError, empty_body, full_body};
use harw_onion::IsolationScope;
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    COMMITTED_PATH, CandidateChallenge, CandidateResponse, CommittedAck, DecisionKind, Digest,
    HandoverState, MAX_ROLLOVER_MESSAGE, MAX_ROLLOVER_STATE, PROBE_PATH, RolloverPlane, STATE_PATH,
    SignedDecision, SignedOffer, VERSION, digest, handover_lineage_path, handover_state_path,
};
use http::{Request, StatusCode, header};
use http_body_util::{BodyExt, Limited};

use super::{
    ClientChannel, ClientOptions, ConnectCancellation, ConnectFailure, ConnectFailureKind,
    ConnectOptions, ConnectStage, Instant, NodeTransportClient, OnionConnector, RemoteConnection,
    SelectedPeer, checked_deadline, during, finish, verified_node_key,
};
use crate::channel_manager::{CarrierFence, ChannelKey, ClientChannelScope};
use crate::rollover::{
    PinCheckpoint, PinRevision, PinSnapshot, RolloverEnrollment, RolloverError, RoutePinStore,
    locator,
};
use fenced_stream::FencedStream;

type Result<T> = std::result::Result<T, RolloverError>;

#[cfg(feature = "operator-command")]
mod dedicated;
mod fenced_stream;
mod managed_status;
#[cfg(feature = "terminal")]
mod terminal;

/// Explicit opt-in owner of managed channels for one separately provisioned
/// client service. Its lifetime also owns the cross-process carrier lease.
pub struct ManagedOnionRollover {
    connector: RolloverCarrier,
    store: Arc<RoutePinStore>,
    active: Mutex<Option<ActivePin>>,
    probing: tokio::sync::Mutex<()>,
    _lease: File,
}

// Pass the original caller's deadline through every authenticated control
// stream, including fallback state reads and receipt reconciliation.
#[derive(Clone, Copy)]
pub(crate) struct ControlIo<'a> {
    pub(crate) cancellation: &'a ConnectCancellation,
    pub(crate) deadline: Option<Instant>,
}

impl<'a> ControlIo<'a> {
    pub(crate) fn standalone(cancellation: &'a ConnectCancellation) -> Self {
        Self {
            cancellation,
            deadline: None,
        }
    }

    // Only the outer guard covers both stages. Each Arti owner receives
    // the configured phase limits separately, even on a standalone call.
    fn dial_deadline(
        self,
        start: Instant,
        budgets: super::OnionConnectBudgets,
    ) -> std::result::Result<Instant, ConnectFailure> {
        let bootstrap = checked_deadline(start, budgets.bootstrap)?;
        Ok(self.limit(checked_deadline(bootstrap, budgets.dial)?))
    }

    fn limit(self, deadline: Instant) -> Instant {
        self.deadline.map_or(deadline, |until| deadline.min(until))
    }
}

#[derive(Clone)]
pub(crate) struct RolloverCarrier {
    node: super::DirectConnector,
    budgets: super::OnionConnectBudgets,
    channels: crate::channel_manager::ChannelManager<RemoteConnection>,
    onion: OnionCarrier,
}

#[derive(Clone)]
enum OnionCarrier {
    Desktop(Arc<harw_onion::OnionClient>),
    #[cfg(all(feature = "onion-vpn", unix))]
    Platform(PlatformRolloverCarrier),
}

#[cfg(all(feature = "onion-vpn", unix))]
mod platform;
#[cfg(all(feature = "onion-vpn", unix))]
pub use platform::{PlatformOnionNetwork, PlatformRolloverCarrier};

impl RolloverCarrier {
    pub(crate) fn desktop(connector: &OnionConnector) -> Self {
        Self {
            node: connector.node.clone(),
            budgets: connector.budgets,
            channels: connector.channels.clone(),
            onion: OnionCarrier::Desktop(connector.client.clone()),
        }
    }

    fn network_generation(&self) -> NonZeroU64 {
        self.channels.network_generation()
    }

    fn require_network(&self, generation: NonZeroU64) -> Result<()> {
        if self.network_generation() != generation {
            return Err(RolloverError::Stale);
        }
        #[cfg(all(feature = "onion-vpn", unix))]
        if let OnionCarrier::Platform(route) = &self.onion {
            route.current(generation)?;
        }
        Ok(())
    }

    async fn dial_isolated(
        &self,
        target: &harw_onion::OnionLocator,
        isolation: IsolationScope,
        deadline: Instant,
        generation: NonZeroU64,
    ) -> std::result::Result<harw_onion::OnionStream, super::ConnectFailure> {
        use super::{ConnectFailure, ConnectFailureKind};
        let stale = || ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Cancelled);
        self.require_network(generation).map_err(|_| stale())?;
        let io = match &self.onion {
            OnionCarrier::Desktop(client) => {
                Box::pin(client.dial_isolated_retaining_client_before(
                    target,
                    isolation,
                    self.budgets.bootstrap,
                    self.budgets.dial,
                    deadline,
                ))
                .await
                .map_err(super::onion_failure)?
            }
            #[cfg(all(feature = "onion-vpn", unix))]
            OnionCarrier::Platform(route) => {
                Box::pin(route.dial(target, isolation, self.budgets, deadline, generation)).await?
            }
        };
        self.require_network(generation).map_err(|_| stale())?;
        Ok(io)
    }
}

/// Exact previously trusted route for an explicit handover state read.
#[derive(Clone, Copy)]
pub enum HandoverSource {
    Active,
    StagedCandidate,
}

struct ActivePin {
    record: Digest,
    fence: CarrierFence,
}

impl OnionConnector {
    /// Bind this Arti owner to one private journal and both exact enrollment
    /// keys. This opt-in path never adopts an offer on an ordinary connect.
    pub fn manage_rollover(&self, store: Arc<RoutePinStore>) -> Result<ManagedOnionRollover> {
        RolloverCarrier::desktop(self)
            .manage(store, false)
            .map(|(carrier, _)| carrier)
    }
}

impl RolloverCarrier {
    pub(crate) fn validate(&self, enrollment: &RolloverEnrollment) -> Result<()> {
        if enrollment.scope.plane != RolloverPlane::Client
            || enrollment.scope.service != CLIENT_ONION_SERVICE
        {
            return Err(RolloverError::Unsupported);
        }
        require_pins(self, enrollment)
    }

    pub(crate) fn manage(
        self,
        store: Arc<RoutePinStore>,
        reconcile: bool,
    ) -> Result<(ManagedOnionRollover, PinSnapshot)> {
        self.validate(store.enrollment())?;
        let (lease, snapshot) = store.lease_carrier_snapshot(reconcile)?;
        Ok((
            ManagedOnionRollover {
                connector: self,
                store,
                active: Mutex::new(None),
                probing: tokio::sync::Mutex::new(()),
                _lease: lease,
            },
            snapshot,
        ))
    }
}

impl ManagedOnionRollover {
    pub(crate) fn external_channel_liveness(
        &self,
        expected: PinRevision,
    ) -> Result<crate::ChannelLiveness> {
        let (snapshot, fence) = self.active_route()?;
        if snapshot.revision() != expected {
            return Err(RolloverError::Stale);
        }
        Ok(fence.liveness())
    }

    pub(crate) fn retire_current(&self) {
        self.retire(&mut self.active());
    }

    pub(crate) fn network_generation(&self) -> NonZeroU64 {
        self.connector.network_generation()
    }

    pub(crate) fn network_is_current(&self, generation: NonZeroU64) -> bool {
        self.connector.require_network(generation).is_ok()
    }

    /// Confirm only a commit that already exists in the exact local journal.
    /// The original operation is read first so a lost response never starts a
    /// new activation. When absent, the fixed, idempotent ACK is submitted.
    pub async fn acknowledge_committed(
        &self,
        expected: PinRevision,
        cancellation: &ConnectCancellation,
    ) -> Result<bool> {
        let io = ControlIo::standalone(cancellation);
        self.acknowledge_committed_checked(expected, io, |_| Ok(()))
            .await
    }

    pub(crate) async fn acknowledge_committed_checked(
        &self,
        expected: PinRevision,
        io: ControlIo<'_>,
        check_checkpoint: impl Fn(PinCheckpoint) -> Result<()>,
    ) -> Result<bool> {
        let cancellation = io.cancellation;
        let _one_probe = self
            .probing
            .try_lock()
            .map_err(|_| RolloverError::Conflict)?;
        let snapshot = self.store.current()?;
        if snapshot.is_recovering() {
            return Err(RolloverError::RecoveryPending);
        }
        if snapshot.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let Some(ack) = snapshot.committed.as_ref() else {
            return Ok(false);
        };
        let enrollment = self.store.enrollment();
        let mut isolation = b"harw:onion-rollover:committed:v1\0".to_vec();
        isolation.extend(enrollment.root_digest);
        isolation.extend(ack.commitment()?);
        let isolation = IsolationScope::from_label(&isolation).map_err(|_| RolloverError::Probe)?;
        let generation = self.connector.network_generation();
        let open = || {
            connect_authenticated(
                &self.connector,
                enrollment,
                snapshot.active().locator(),
                isolation,
                generation,
                io,
            )
        };
        let (mut transport, deadline) = open().await?;
        let check_authority = || {
            let current = self.store.current()?;
            if current.revision() != expected {
                return Err(RolloverError::Stale);
            }
            check_checkpoint(current.checkpoint())?;
            if cancellation.is_cancelled() {
                return Err(super::cancelled(ConnectStage::RolloverProbe).into());
            }
            self.connector
                .require_network(generation)
                .map_err(|_| RolloverError::Stale)
        };
        let check_current = |deadline| -> Result<()> {
            check_authority()?;
            if Instant::now() >= deadline {
                return Err(ConnectFailure::new(
                    ConnectStage::RolloverProbe,
                    ConnectFailureKind::Timeout,
                )
                .into());
            }
            Ok(())
        };
        let read_request = || {
            Request::get(ack.read_path()?)
                .header(header::HOST, "localhost")
                .body(empty_body())
                .map_err(|_| RolloverError::Probe)
        };
        let mut submitted = false;
        let receive = async {
            if receive_commit_ack(&mut transport, read_request()?, ack).await? {
                return Ok(());
            }
            let body = serde_json::to_vec(ack).map_err(|_| RolloverError::Probe)?;
            let submit = Request::post(COMMITTED_PATH)
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(full_body(body))
                .map_err(|_| RolloverError::Probe)?;
            check_current(deadline)?;
            submitted = true;
            if !receive_commit_ack(&mut transport, submit, ack).await? {
                return Err(RolloverError::Probe);
            }
            Ok(())
        };
        let outcome = during(ConnectStage::RolloverProbe, deadline, cancellation, receive)
            .await
            .map_err(RolloverError::Connect)
            .and_then(|result| result);
        match outcome {
            Ok(()) => check_current(deadline)?,
            Err(error)
                if submitted
                    && matches!(&error, RolloverError::Connect(failure)
                    if failure.stage() == ConnectStage::RolloverProbe && failure.is_retryable()) =>
            {
                // This reply may have been lost after the durable write.
                // Only look up the original ACK on a new authenticated stream.
                drop(transport);
                check_authority()?;
                let (mut successor, deadline) = open().await?;
                check_current(deadline)?;
                let present = during(
                    ConnectStage::RolloverProbe,
                    deadline,
                    cancellation,
                    receive_commit_ack(&mut successor, read_request()?, ack),
                )
                .await??;
                check_current(deadline)?;
                if !present {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        Ok(true)
    }

    /// Fetch signed state from the selected exact Onion endpoint. This call
    /// does not stage, probe, commit, fallback, or replay application effects.
    pub async fn read_handover(
        &self,
        expected: PinRevision,
        source: HandoverSource,
        cancellation: &ConnectCancellation,
    ) -> Result<Option<HandoverState>> {
        self.read_handover_with(expected, source, ControlIo::standalone(cancellation))
            .await
    }

    pub(crate) async fn read_handover_with(
        &self,
        expected: PinRevision,
        source: HandoverSource,
        io: ControlIo<'_>,
    ) -> Result<Option<HandoverState>> {
        let cancellation = io.cancellation;
        let snapshot = self.store.current()?;
        if snapshot.is_recovering() {
            return Err(RolloverError::RecoveryPending);
        }
        if snapshot.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let candidate;
        let route = match source {
            HandoverSource::Active => snapshot.active().locator(),
            HandoverSource::StagedCandidate => {
                let offer = snapshot.pending().ok_or(RolloverError::Stale)?;
                candidate = locator(&offer.offer.candidate)?;
                candidate.locator()
            }
        };
        let wanted = snapshot
            .pending()
            .map(|pending| pending.offer.commitment())
            .transpose()?;
        let lineage = snapshot.lineage();
        let exact_path = wanted.map_or_else(|| handover_lineage_path(lineage), handover_state_path);
        let enrollment = self.store.enrollment();
        let mut isolation = b"harw:onion-rollover:state:v1\0".to_vec();
        isolation.extend(enrollment.root_digest);
        isolation.extend(snapshot.active_record());
        let isolation = IsolationScope::from_label(&isolation).map_err(|_| RolloverError::Probe)?;
        let network = self.connector.network_generation();
        let (mut transport, deadline) =
            connect_authenticated(&self.connector, enrollment, route, isolation, network, io)
                .await?;
        let response = async {
            for (path, targeted) in [(exact_path.as_str(), true), (STATE_PATH, false)] {
                let request = Request::get(path)
                    .header(header::HOST, "localhost")
                    .body(empty_body())
                    .map_err(|_| RolloverError::Probe)?;
                let response = transport
                    .send_request(request)
                    .await
                    .map_err(rollover_control_transport_failure)?;
                if !control_response_has_body(response.status())? {
                    continue;
                }
                let state = verify_handover_response(response, enrollment).await?;
                if matches_handover_query(&state, wanted, lineage, targeted)? {
                    return Ok::<_, RolloverError>(Some(state));
                }
            }
            Ok(None)
        };
        let response = during(
            ConnectStage::RolloverProbe,
            deadline,
            cancellation,
            response,
        )
        .await;
        self.connector.require_network(network)?;
        let state = response??;
        if self.store.current()?.revision() != expected {
            return Err(RolloverError::Stale);
        }
        self.connector.require_network(network)?;
        Ok(state)
    }

    /// Independently verify the exact staged offer over its candidate and
    /// deliver its authenticated stage observation. The primary is unchanged.
    pub async fn probe_staged(
        &self,
        expected: PinRevision,
        cancellation: &ConnectCancellation,
    ) -> Result<()> {
        self.probe_staged_checked(expected, ControlIo::standalone(cancellation), |_| Ok(()))
            .await
    }

    pub(crate) async fn probe_staged_checked(
        &self,
        expected: PinRevision,
        io: ControlIo<'_>,
        check_checkpoint: impl FnOnce(PinCheckpoint) -> Result<()>,
    ) -> Result<()> {
        let cancellation = io.cancellation;
        let _one_probe = self
            .probing
            .try_lock()
            .map_err(|_| RolloverError::Conflict)?;
        let snapshot = self.store.current()?;
        if snapshot.is_recovering() {
            return Err(RolloverError::RecoveryPending);
        }
        if snapshot.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let pending = snapshot.pending().ok_or(RolloverError::Stale)?;
        if !pending.offer.is_live(crate::rollover::now_ms()?) {
            return Err(RolloverError::Expired);
        }
        let proof = probe(
            &self.connector,
            self.store.enrollment(),
            expected,
            pending,
            None,
            io,
            || {
                // The controller can record staging as soon as it receives
                // this challenge. Check the local floor after the dial.
                let current = self.store.current()?;
                if current.revision() != expected {
                    return Err(RolloverError::Stale);
                }
                check_checkpoint(current.checkpoint())?;
                if !pending.offer.is_live(crate::rollover::now_ms()?) {
                    return Err(RolloverError::Expired);
                }
                Ok(())
            },
        )
        .await?;
        proof.require_live(
            self.store.enrollment().root_digest,
            expected,
            pending.offer.commitment()?,
        )?;
        if cancellation.is_cancelled()
            || self.store.current()?.revision() != expected
            || self.connector.require_network(proof.network).is_err()
        {
            return Err(RolloverError::Stale);
        }
        Ok(())
    }

    /// Read the durable primary and verify provenance for the selected channel.
    pub async fn acquire_channel(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Arc<RemoteConnection>> {
        self.acquire_visit(channel, purpose, options, deadline, cancellation, None)
            .await
    }

    pub(crate) async fn acquire_visit(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        lease: Option<&mut Option<crate::channel_manager::UniqueChannelLease<RemoteConnection>>>,
    ) -> Result<Arc<RemoteConnection>> {
        // Never attach a registration to a cached read, or to another
        // registration with a reused caller label. Its lease owns the exact
        // manager row, including a failed or cancelled negotiation.
        let wake = crate::conn::wake::requested(&options);
        let private_purpose;
        let purpose = if wake {
            if lease.as_ref().is_none_or(|slot| slot.is_some())
                || !(1..=256).contains(&purpose.len())
                || !channel.dod_wake_hello(
                    harw_protocol::session_wire::SESSION_WIRE_MINOR,
                    options.requested_caps,
                    &options.features,
                )
            {
                return Err(RolloverError::Unsupported);
            }
            let visit = harw_types::SessionId::new();
            private_purpose = [digest(purpose), digest(visit.as_str().as_bytes())].concat();
            private_purpose.as_slice()
        } else {
            purpose
        };
        let label = match channel {
            ClientChannel::Session => b"session".as_slice(),
            ClientChannel::Files => b"files".as_slice(),
            ClientChannel::Dod if wake => b"dod-wake".as_slice(),
            ClientChannel::Dod => b"dod".as_slice(),
            ClientChannel::Assistant => b"assistant-presentation".as_slice(),
            ClientChannel::Endpoint => b"endpoint-diagnostics".as_slice(),
            domain if domain.domain_route().is_some() => domain
                .domain_route()
                .ok_or(RolloverError::Unsupported)?
                .1
                .as_bytes(),
            _ => return Err(RolloverError::Unsupported),
        };
        let enrollment = self.store.enrollment();
        require_pins(&self.connector, enrollment)?;
        let (snapshot, fence) = self.active_route()?;
        let locator = snapshot.active().clone();
        let scope = &enrollment.scope;
        let network = self.connector.network_generation();
        let key = self.channel_key(channel, purpose, &options, &locator, &fence, network)?;
        let lifetime = key.managed_liveness(&fence);
        if let Some(lease) = lease
            && lease.as_ref().is_none_or(|lease| lease.key() != &key)
        {
            *lease = Some(self.connector.channels.lease_unique(key.clone()));
        }
        let isolation = carrier_isolation_label(
            enrollment.root_digest,
            snapshot.active_record(),
            purpose,
            label,
        );
        let isolation =
            IsolationScope::from_label(&isolation).map_err(|_| RolloverError::Invalid)?;
        let connector = self.connector.clone();
        let node = enrollment.peer.clone();
        let fingerprint = scope.transport_fingerprint;
        let connection = self
            .connector
            .channels
            .acquire(key, deadline, cancellation, move |cancel| {
                let connector = connector.clone();
                let node = node.clone();
                let locator = locator.clone();
                let options = options.clone();
                let lifetime = lifetime.clone();
                async move {
                    let io = Box::pin(connector.dial_isolated(
                        locator.locator(),
                        isolation,
                        deadline,
                        network,
                    ))
                    .await?;
                    let transport = transport_options(&connector);
                    let client = NodeTransportClient::connect_over(
                        io,
                        &connector.node.local,
                        &node,
                        connector.node.verifier.as_ref(),
                        &transport,
                    )
                    .await
                    .map_err(super::node_failure)?;
                    let peer = SelectedPeer {
                        node: &node,
                        fingerprint: Some(fingerprint),
                    };
                    finish(
                        client,
                        peer,
                        channel,
                        locator.generation(),
                        &options,
                        deadline,
                        &cancel,
                        Some(lifetime),
                    )
                    .await
                }
            })
            .await?;
        if let Err(error) = self.connector.require_network(network) {
            connection.abort_transport();
            return Err(error);
        }
        Ok(connection)
    }

    fn channel_key(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        options: &ConnectOptions,
        locator: &harw_onion::rotation::LocatorVersion,
        fence: &CarrierFence,
        network: NonZeroU64,
    ) -> Result<ChannelKey> {
        let enrollment = self.store.enrollment();
        let scope = &enrollment.scope;
        let key = ChannelKey::client(
            scope.recipient_fingerprint,
            enrollment.peer.clone(),
            scope.transport_fingerprint,
            locator.locator().clone(),
            channel,
            ClientChannelScope {
                profile_revision: NonZeroU64::new(scope.enrollment_revision)
                    .ok_or(RolloverError::Scope)?,
                locator_generation: locator.generation(),
                network_generation: network,
                purpose,
            },
            options,
        )
        .map_err(|_| RolloverError::Invalid)?
        .for_carrier(fence.clone());
        if channel == ClientChannel::Session {
            return Ok(key);
        }
        Ok(key.with_optional_route(self.connector.channels.optional_route()))
    }

    pub(crate) fn retire_visit(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        options: &ConnectOptions,
    ) {
        let active = self.active();
        let Some(pin) = active.as_ref() else {
            return;
        };
        let Ok(current) = self.store.current() else {
            return;
        };
        if pin.record != current.active_record() {
            return;
        }
        let network = self.connector.network_generation();
        if let Ok(key) = self.channel_key(
            channel,
            purpose,
            options,
            current.active(),
            &pin.fence,
            network,
        ) {
            self.connector.channels.retire(&key);
        }
    }

    /// Commit only after a fresh candidate probe over this carrier's own
    /// Arti client. The old scoped channels retire before a possible write.
    pub async fn commit(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        cancellation: &ConnectCancellation,
    ) -> Result<PinSnapshot> {
        self.commit_checked(
            expected,
            decision,
            ControlIo::standalone(cancellation),
            |_| Ok(()),
        )
        .await
    }

    pub(crate) async fn commit_checked(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        io: ControlIo<'_>,
        check_checkpoint: impl FnOnce(PinCheckpoint) -> Result<()>,
    ) -> Result<PinSnapshot> {
        let cancellation = io.cancellation;
        let _one_probe = self
            .probing
            .try_lock()
            .map_err(|_| RolloverError::Conflict)?;
        let pending = self.store.pending_commit(expected, &decision)?;
        let proof = probe(
            &self.connector,
            self.store.enrollment(),
            expected,
            &pending,
            Some(&decision),
            io,
            || Ok(()),
        )
        .await?;
        let network = proof.network;
        let mut active = self.active();
        self.store.commit(
            expected,
            decision,
            ClientCommitProof(proof),
            check_checkpoint,
            || {
                if cancellation.is_cancelled() || self.connector.require_network(network).is_err() {
                    return Err(RolloverError::Probe);
                }
                self.retire(&mut active);
                Ok(())
            },
        )
    }

    pub(crate) fn stage_recovery(
        &self,
        expected: PinRevision,
        chain: &[(SignedOffer, SignedDecision)],
    ) -> Result<PinSnapshot> {
        let mut active = self.active();
        self.store
            .stage_recovery(expected, chain, || self.retire(&mut active))
    }

    pub(crate) async fn finish_recovery(
        &self,
        expected: PinRevision,
        io: ControlIo<'_>,
        check_checkpoint: impl FnOnce(PinCheckpoint) -> Result<()>,
    ) -> Result<PinSnapshot> {
        let cancellation = io.cancellation;
        let _one_probe = self
            .probing
            .try_lock()
            .map_err(|_| RolloverError::Conflict)?;
        let (candidate, decision) = self.store.recovery_transition(expected)?;
        let proof = probe(
            &self.connector,
            self.store.enrollment(),
            expected,
            &candidate,
            Some(&decision),
            io,
            || Ok(()),
        )
        .await
        .map_err(pending_recovery_proof)?;
        let network = proof.network;
        let mut active = self.active();
        self.store
            .finish_recovery(expected, ClientCommitProof(proof), check_checkpoint, || {
                if cancellation.is_cancelled() || self.connector.require_network(network).is_err() {
                    return Err(RolloverError::Probe);
                }
                self.retire(&mut active);
                Ok(())
            })
    }

    /// Resolve a marked journal from its durable original outcome.
    pub fn reconcile(&self) -> Result<PinSnapshot> {
        let mut active = self.active();
        let current = self.store.reconcile();
        if current.as_ref().is_err()
            || current
                .as_ref()
                .is_ok_and(|snapshot| snapshot.is_recovering())
            || active.as_ref().is_some_and(|pin| {
                current
                    .as_ref()
                    .is_ok_and(|snapshot| pin.record != snapshot.active_record())
            })
        {
            self.retire(&mut active);
        }
        current
    }

    fn active_route(&self) -> Result<(PinSnapshot, CarrierFence)> {
        let mut active = self.active();
        let snapshot = match self.store.current() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                if !matches!(error, RolloverError::Conflict) {
                    self.retire(&mut active);
                }
                return Err(error);
            }
        };
        if snapshot.is_recovering() {
            self.retire(&mut active);
            return Err(RolloverError::RecoveryPending);
        }
        if active
            .as_ref()
            .is_some_and(|pin| pin.record != snapshot.active_record())
        {
            self.retire(&mut active);
        }
        let pin = active.get_or_insert_with(|| ActivePin {
            record: snapshot.active_record(),
            fence: CarrierFence::default(),
        });
        Ok((snapshot, pin.fence.clone()))
    }

    fn active(&self) -> MutexGuard<'_, Option<ActivePin>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn retire(&self, active: &mut Option<ActivePin>) {
        if let Some(old) = active.take() {
            self.connector.channels.retire_carrier(&old.fence);
        }
    }
}

fn pending_recovery_proof(error: RolloverError) -> RolloverError {
    // The verified plan still fences its predecessor. Report an unmet live
    // proof separately from an invalid proof or a failure of the local store.
    if matches!(&error, RolloverError::Connect(failure) if failure.is_retryable()) {
        return RolloverError::RecoveryPending;
    }
    error
}

async fn receive_commit_ack(
    transport: &mut NodeTransportClient,
    request: Request<harw_node_transport::NodeBody>,
    expected: &CommittedAck,
) -> Result<bool> {
    let response = transport
        .send_request(request)
        .await
        .map_err(rollover_control_transport_failure)?;
    let Some(receipt) = decode_commit_ack(response).await? else {
        return Ok(false);
    };
    if receipt != *expected {
        return Err(RolloverError::Probe);
    }
    Ok(true)
}

async fn decode_commit_ack(
    response: http::Response<hyper::body::Incoming>,
) -> Result<Option<CommittedAck>> {
    let present = control_response_has_body(response.status())?;
    if present
        && response.headers().get(header::CONTENT_TYPE)
            != Some(&header::HeaderValue::from_static("application/json"))
    {
        return Err(RolloverError::Probe);
    }
    // Both branches must consume the complete response. A malformed 404
    // cannot authorize submitting an ACK that may already be durable.
    let limit = if present { MAX_ROLLOVER_MESSAGE } else { 0 };
    let body = Limited::new(response.into_body(), limit)
        .collect()
        .await
        .map_err(rollover_control_body_failure)?;
    if body.trailers().is_some() {
        return Err(RolloverError::Probe);
    }
    if !present {
        return Ok(None);
    }
    Ok(Some(CommittedAck::from_wire(&body.to_bytes())?))
}

fn control_response_has_body(status: StatusCode) -> Result<bool> {
    match status {
        StatusCode::OK => Ok(true),
        StatusCode::NOT_FOUND => Ok(false),
        // The authenticated controller may be busy or retiring this publication.
        StatusCode::SERVICE_UNAVAILABLE => Err(ConnectFailure::new(
            ConnectStage::RolloverProbe,
            ConnectFailureKind::Unavailable,
        )
        .into()),
        _ => Err(RolloverError::Probe),
    }
}

fn rollover_control_http_failure(error: &hyper::Error) -> RolloverError {
    if error.is_canceled() {
        return ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Unavailable)
            .into();
    }
    let kind = super::http_failure_kind(error);
    let kind = std::error::Error::source(error)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .map_or(kind, |source| super::io_failure_kind(source, kind));
    match kind {
        ConnectFailureKind::Unavailable | ConnectFailureKind::Timeout => {
            ConnectFailure::new(ConnectStage::RolloverProbe, kind).into()
        }
        _ => RolloverError::Probe,
    }
}

fn rollover_control_transport_failure(error: TransportError) -> RolloverError {
    match error {
        TransportError::Http(error) => rollover_control_http_failure(&error),
        _ => RolloverError::Probe,
    }
}

fn rollover_control_body_failure(error: Box<dyn std::error::Error + Send + Sync>) -> RolloverError {
    error
        .downcast_ref::<hyper::Error>()
        .map_or(RolloverError::Probe, rollover_control_http_failure)
}

#[cfg(test)]
mod commit_ack_tests {
    use super::*;

    #[test]
    fn managed_control_streams_share_one_absolute_deadline() -> Result<()> {
        let seconds = std::time::Duration::from_secs;
        let budgets = crate::OnionConnectBudgets {
            bootstrap: seconds(240),
            dial: seconds(60),
            node_handshake: seconds(60),
        };
        let start = Instant::now();
        let until = start + seconds(90);
        let cancellation = ConnectCancellation::new();
        let io = ControlIo {
            cancellation: &cancellation,
            deadline: Some(until),
        };
        // A later probe or receipt read inherits the same upper bound.
        for elapsed in [0, 40, 85] {
            let now = start + seconds(elapsed);
            assert_eq!(io.dial_deadline(now, budgets)?, until);
            let handshake = now + budgets.node_handshake;
            assert_eq!(io.limit(handshake), handshake.min(until));
        }
        let independent = ControlIo::standalone(&cancellation);
        assert_eq!(
            independent.dial_deadline(start, budgets)?,
            start + seconds(300)
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_a_complete_empty_receipt_miss_permits_submission()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use hyper_util::rt::TokioIo;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (reply, missing) in [
            (b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".as_slice(), true),
            (b"HTTP/1.1 404 Not Found\r\nContent-Length: 1\r\n\r\nx".as_slice(), false),
            (b"HTTP/1.1 404 Not Found\r\nContent-Length: 1\r\n\r\n".as_slice(), false),
            (
                b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\nTrailer: X-Test\r\n\r\n0\r\nX-Test: value\r\n\r\n".as_slice(),
                false,
            ),
        ] {
            let (client, mut server) = tokio::io::duplex(1024);
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(client)).await?;
            let driver = tokio::spawn(connection);
            let request = Request::get(COMMITTED_PATH)
                .header(header::HOST, "localhost")
                .body(empty_body())?;
            let send_reply = async move {
                let mut request = [0; 512];
                assert!(server.read(&mut request).await? > 0);
                server.write_all(reply).await?;
                server.shutdown().await
            };
            let (response, sent) = tokio::join!(sender.send_request(request), send_reply);
            sent?;
            let result = decode_commit_ack(response?).await;
            if missing {
                assert!(matches!(result, Ok(None)));
            } else {
                assert!(result.is_err());
            }
            driver.abort();
        }
        Ok(())
    }

    #[test]
    fn durable_recovery_distinguishes_unavailable_candidate_from_rejected_proof() {
        for stage in [
            ConnectStage::TorBootstrap,
            ConnectStage::Dial,
            ConnectStage::NodeHandshake,
            ConnectStage::RolloverProbe,
        ] {
            for kind in [ConnectFailureKind::Unavailable, ConnectFailureKind::Timeout] {
                assert!(matches!(
                    pending_recovery_proof(ConnectFailure::new(stage, kind).into()),
                    RolloverError::RecoveryPending
                ));
            }
        }
        for kind in [
            ConnectFailureKind::PinMismatch,
            ConnectFailureKind::AuthorityDenied,
            ConnectFailureKind::Cancelled,
        ] {
            assert!(matches!(
                pending_recovery_proof(ConnectFailure::new(ConnectStage::NodeHandshake, kind).into()),
                RolloverError::Connect(failure) if failure.kind() == kind
            ));
        }
        assert!(matches!(
            pending_recovery_proof(RolloverError::Probe),
            RolloverError::Probe
        ));
        assert!(matches!(
            pending_recovery_proof(RolloverError::Signature),
            RolloverError::Signature
        ));
    }

    #[tokio::test]
    async fn handover_get_retirement_is_retryable_during_headers_or_body()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use hyper_util::rt::TokioIo;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (partial_response, has_headers) in [
            (b"".as_slice(), false),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n{".as_slice(),
                true,
            ),
        ] {
            let (client, mut predecessor) = tokio::io::duplex(1024);
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(client)).await?;
            let driver = tokio::spawn(connection);
            let request = Request::get(STATE_PATH)
                .header(header::HOST, "localhost")
                .body(empty_body())?;
            let close = async move {
                let mut request = [0; 512];
                assert!(predecessor.read(&mut request).await? > 0);
                predecessor.write_all(partial_response).await?;
                predecessor.shutdown().await
            };
            let (response, closed) = tokio::join!(sender.send_request(request), close);
            closed?;
            let error = if has_headers {
                let error = Limited::new(response?.into_body(), MAX_ROLLOVER_STATE)
                    .collect()
                    .await
                    .expect_err("retired predecessor truncated its body");
                rollover_control_body_failure(error)
            } else {
                let error = response.expect_err("retired predecessor sent no headers");
                rollover_control_transport_failure(error.into())
            };
            assert!(matches!(
                error,
                RolloverError::Connect(error) if error.is_retryable()
                    && error.stage() == ConnectStage::RolloverProbe
            ));
            driver.abort();
        }
        Ok(())
    }

    #[test]
    fn control_replies_stay_bound_to_the_exact_offer_lineage_and_commit() -> Result<()> {
        use harw_protocol::onion_rollover::{
            HandoverProgress, ML_DSA_87_SIGNATURE_BYTES, RouteDecision, RouteOffer, RouteVersion,
        };

        let offer = SignedOffer {
            signature: vec![6; ML_DSA_87_SIGNATURE_BYTES],
            offer: RouteOffer {
                version: VERSION,
                scope: harw_protocol::onion_rollover::RouteScope {
                    deployment: "deployment".into(),
                    service: CLIENT_ONION_SERVICE.into(),
                    plane: RolloverPlane::Client,
                    node: "owner".into(),
                    transport_fingerprint: [1; 32],
                    tenant: "tenant".into(),
                    recipient_node: "client".into(),
                    recipient_fingerprint: [2; 32],
                    enrollment_revision: 3,
                    policy_revision: 4,
                    authority_id: "authority".into(),
                    authority_version: 1,
                },
                prior: RouteVersion {
                    generation: 1,
                    locator: "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443"
                        .into(),
                },
                prior_high_water: 1,
                prior_record: [3; 32],
                prior_lineage: [3; 32],
                candidate: RouteVersion {
                    generation: 2,
                    locator: "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443"
                        .into(),
                },
                rotation_id: [4; 16],
                probe_nonce: [5; 32],
                not_before_ms: 100,
                expires_at_ms: 200,
            },
        };
        let decision = SignedDecision {
            signature: vec![7; ML_DSA_87_SIGNATURE_BYTES],
            decision: RouteDecision {
                version: VERSION,
                offer_digest: offer.offer.commitment()?,
                rotation_id: offer.offer.rotation_id,
                candidate_generation: 2,
                decided_at_ms: 125,
                decision_epoch: 1,
                kind: DecisionKind::Commit {
                    drain_until_ms: 150,
                },
            },
        };
        let mut observed = HandoverState {
            offer: offer.clone(),
            decision: None,
            progress: HandoverProgress {
                required: 1,
                staged: 1,
                committed: 0,
            },
        };
        let wanted = offer.offer.commitment()?;
        let lineage = offer.offer.prior_lineage;
        let mut unrelated = wanted;
        unrelated[0] ^= 1;
        assert!(matches_handover_query(
            &observed,
            Some(wanted),
            lineage,
            true
        )?);
        assert!(matches_handover_query(&observed, None, lineage, true)?);
        assert!(matches!(
            matches_handover_query(&observed, Some(unrelated), lineage, true),
            Err(RolloverError::Conflict)
        ));
        assert!(!matches_handover_query(
            &observed,
            Some(unrelated),
            lineage,
            false
        )?);
        assert!(matches!(
            exact_candidate_commit(&observed, &offer, &decision),
            Err(RolloverError::RecoveryPending)
        ));
        observed.decision = Some(decision.clone());
        assert_eq!(
            exact_candidate_commit(&observed, &offer, &decision)?,
            decision.decision.commitment()?
        );
        let mut different = decision.clone();
        different.decision.kind = DecisionKind::Abort;
        observed.decision = Some(different);
        assert!(matches!(
            exact_candidate_commit(&observed, &offer, &decision),
            Err(RolloverError::Conflict)
        ));
        Ok(())
    }

    #[test]
    fn busy_control_response_is_retryable_and_refusal_is_terminal() {
        assert!(matches!(
            control_response_has_body(StatusCode::OK),
            Ok(true)
        ));
        assert!(matches!(
            control_response_has_body(StatusCode::NOT_FOUND),
            Ok(false)
        ));
        assert!(matches!(
            control_response_has_body(StatusCode::SERVICE_UNAVAILABLE),
            Err(RolloverError::Connect(error)) if error.is_retryable()
                && error.stage() == ConnectStage::RolloverProbe
        ));
        assert!(matches!(
            control_response_has_body(StatusCode::FORBIDDEN),
            Err(RolloverError::Probe)
        ));
    }
}

impl Drop for ManagedOnionRollover {
    fn drop(&mut self) {
        self.retire(&mut self.active());
    }
}

/// A live connection and its exact verified reservation. Only the Arti
/// probe in this module can construct it.
struct CandidateProof {
    transport: NodeTransportClient,
    root: Digest,
    revision: PinRevision,
    offer: Digest,
    observed_commit: Option<Digest>,
    network: NonZeroU64,
    deadline: Instant,
}

/// Candidate challenge with an exact controller decision already observed on
/// that authenticated connection before the challenge went out.
pub(crate) struct ClientCommitProof(CandidateProof);

impl ClientCommitProof {
    pub(crate) fn require_live(
        &self,
        root: Digest,
        revision: PinRevision,
        offer: Digest,
        decision: Digest,
    ) -> Result<()> {
        if self.0.observed_commit != Some(decision) {
            return Err(RolloverError::Probe);
        }
        self.0.require_live(root, revision, offer)
    }
}

impl CandidateProof {
    fn require_live(&self, root: Digest, revision: PinRevision, offer: Digest) -> Result<()> {
        if self.root != root
            || self.revision != revision
            || self.offer != offer
            || Instant::now() >= self.deadline
            || !self
                .transport
                .owner_process_channel_binding()
                .is_some_and(|binding| binding.is_live())
        {
            return Err(RolloverError::Probe);
        }
        Ok(())
    }
}

async fn probe(
    connector: &RolloverCarrier,
    enrollment: &RolloverEnrollment,
    revision: PinRevision,
    pending: &SignedOffer,
    committed_decision: Option<&SignedDecision>,
    io: ControlIo<'_>,
    before_request: impl FnOnce() -> Result<()>,
) -> Result<CandidateProof> {
    let cancellation = io.cancellation;
    require_pins(connector, enrollment)?;
    let network = connector.network_generation();
    let route = locator(&pending.offer.candidate)?;
    let offer = pending.offer.commitment()?;
    let mut challenge = [0; 32];
    aws_lc_rs::rand::fill(&mut challenge).map_err(|_| RolloverError::Probe)?;
    let expected = CandidateChallenge {
        version: VERSION,
        scope: enrollment.scope.clone(),
        candidate: pending.offer.candidate.clone(),
        offer_digest: offer,
        rotation_id: pending.offer.rotation_id,
        probe_nonce: pending.offer.probe_nonce,
        staged_checkpoint: pending.offer.staged_checkpoint(enrollment.root_digest)?,
        challenge,
    };
    let mut isolation = b"harw:onion-rollover:probe:v1\0".to_vec();
    isolation.extend(enrollment.root_digest);
    isolation.extend(offer);
    isolation.extend(challenge);
    let isolation = IsolationScope::from_label(&isolation).map_err(|_| RolloverError::Probe)?;
    let (mut transport, deadline) = connect_authenticated(
        connector,
        enrollment,
        route.locator(),
        isolation,
        network,
        io,
    )
    .await?;

    let body = serde_json::to_vec(&expected).map_err(|_| RolloverError::Probe)?;
    let request = Request::post(PROBE_PATH)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(full_body(body))
        .map_err(|_| RolloverError::Probe)?;
    let response = async {
        let observed_commit = if let Some(decision) = committed_decision {
            // Read first. With this exact commit already visible, a later
            // challenge can only succeed on the controller's active route.
            Some(read_candidate_commit(&mut transport, enrollment, pending, decision).await?)
        } else {
            None
        };
        before_request()?;
        if cancellation.is_cancelled() {
            return Err(super::cancelled(ConnectStage::RolloverProbe).into());
        }
        if Instant::now() >= deadline {
            return Err(ConnectFailure::new(
                ConnectStage::RolloverProbe,
                ConnectFailureKind::Timeout,
            )
            .into());
        }
        connector.require_network(network)?;
        let response = transport
            .send_request(request)
            .await
            .map_err(|_| RolloverError::Probe)?;
        if response.status() != StatusCode::OK {
            return Err(RolloverError::Probe);
        }
        let bytes = Limited::new(response.into_body(), MAX_ROLLOVER_MESSAGE)
            .collect()
            .await
            .map_err(|_| RolloverError::Probe)?
            .to_bytes();
        CandidateResponse::verify_wire(&bytes, &expected).map_err(|_| RolloverError::Probe)?;
        Ok(observed_commit)
    };
    let observed_commit = during(
        ConnectStage::RolloverProbe,
        deadline,
        cancellation,
        response,
    )
    .await
    .map_err(RolloverError::Connect)??;
    if verified_node_key(&transport, &enrollment.peer)
        != Some(enrollment.scope.transport_fingerprint)
    {
        return Err(RolloverError::Probe);
    }
    connector.require_network(network)?;
    Ok(CandidateProof {
        transport,
        root: enrollment.root_digest,
        revision,
        offer,
        observed_commit,
        network,
        deadline,
    })
}

fn matches_handover_query(
    state: &HandoverState,
    wanted_offer: Option<Digest>,
    lineage: Digest,
    targeted: bool,
) -> Result<bool> {
    let matches = match wanted_offer {
        Some(offer) => state.offer.offer.commitment()? == offer,
        None => {
            state.offer.offer.prior_lineage == lineage
                || state
                    .decision
                    .as_ref()
                    .is_some_and(|decision| decision.decision.commitment().ok() == Some(lineage))
        }
    };
    if targeted && !matches {
        // A targeted GET may report absence with 404. A signed 200 response
        // for a different record contradicts the request.
        return Err(RolloverError::Conflict);
    }
    Ok(matches)
}

async fn verify_handover_response(
    response: http::Response<hyper::body::Incoming>,
    enrollment: &RolloverEnrollment,
) -> Result<HandoverState> {
    let bytes = Limited::new(response.into_body(), MAX_ROLLOVER_STATE)
        .collect()
        .await
        .map_err(rollover_control_body_failure)?
        .to_bytes();
    let state = HandoverState::from_wire(&bytes)?;
    enrollment.verify_handover(&state)?;
    Ok(state)
}

async fn read_candidate_commit(
    transport: &mut NodeTransportClient,
    enrollment: &RolloverEnrollment,
    offer: &SignedOffer,
    decision: &SignedDecision,
) -> Result<Digest> {
    let request = Request::get(handover_state_path(offer.offer.commitment()?))
        .header(header::HOST, "localhost")
        .body(empty_body())
        .map_err(|_| RolloverError::Probe)?;
    let response = transport
        .send_request(request)
        .await
        .map_err(rollover_control_transport_failure)?;
    let status = response.status();
    if !control_response_has_body(status)? {
        return Err(RolloverError::RecoveryPending);
    }
    let state = verify_handover_response(response, enrollment).await?;
    exact_candidate_commit(&state, offer, decision)
}

fn exact_candidate_commit(
    state: &HandoverState,
    offer: &SignedOffer,
    decision: &SignedDecision,
) -> Result<Digest> {
    if &state.offer != offer {
        return Err(RolloverError::Conflict);
    }
    let observed = state
        .decision
        .as_ref()
        .ok_or(RolloverError::RecoveryPending)?;
    if observed != decision || !matches!(observed.decision.kind, DecisionKind::Commit { .. }) {
        return Err(RolloverError::Conflict);
    }
    Ok(observed.decision.commitment()?)
}

async fn connect_authenticated(
    connector: &RolloverCarrier,
    enrollment: &RolloverEnrollment,
    target: &harw_onion::OnionLocator,
    isolation: IsolationScope,
    network: NonZeroU64,
    io: ControlIo<'_>,
) -> Result<(NodeTransportClient, Instant)> {
    require_pins(connector, enrollment)?;
    let cancellation = io.cancellation;
    let dial_deadline = io.dial_deadline(Instant::now(), connector.budgets)?;
    let lifetime = connector
        .channels
        .network_liveness(network)
        .ok_or_else(|| super::cancelled(ConnectStage::Dial))?;
    let dialed = during(ConnectStage::Dial, dial_deadline, cancellation, async {
        tokio::select! {
            biased;
            () = lifetime.retired() => Err(super::cancelled(ConnectStage::Dial)),
            dial = connector.dial_isolated(target, isolation, dial_deadline, network) => dial,
        }
    })
    .await;
    connector.require_network(network)?;
    let stream = FencedStream::new(dialed??, lifetime, ());
    let options = transport_options(connector);
    let deadline = io.limit(checked_deadline(Instant::now(), options.handshake_timeout)?);
    let handshake = during(
        ConnectStage::NodeHandshake,
        deadline,
        cancellation,
        NodeTransportClient::connect_over(
            stream,
            &connector.node.local,
            &enrollment.peer,
            connector.node.verifier.as_ref(),
            &options,
        ),
    )
    .await;
    connector.require_network(network)?;
    let transport = handshake?.map_err(|error| match error {
        error @ TransportError::Handshake(HandshakeError::RejectedByPeer) => {
            // An explicit refusal cannot authorize a rollover retry or fallback.
            ConnectFailure::caused_by(
                ConnectStage::NodeHandshake,
                ConnectFailureKind::AuthorityDenied,
                error,
            )
        }
        error => super::node_failure(error),
    })?;
    require_pins(connector, enrollment)?;
    if verified_node_key(&transport, &enrollment.peer)
        != Some(enrollment.scope.transport_fingerprint)
    {
        return Err(RolloverError::Probe);
    }
    connector.require_network(network)?;
    Ok((transport, deadline))
}

fn require_pins(connector: &RolloverCarrier, enrollment: &RolloverEnrollment) -> Result<()> {
    let local = &connector.node.local.identity;
    if local.node_id.as_str() != enrollment.scope.recipient_node
        || local.public_key != enrollment.recipient_key
        || !connector
            .node
            .verifier
            .sealed_peer_verifier()
            .is_some_and(|pins| pins.matches_pin(&enrollment.peer, &enrollment.remote_key))
    {
        return Err(RolloverError::Scope);
    }
    Ok(())
}

fn transport_options(connector: &RolloverCarrier) -> ClientOptions {
    ClientOptions {
        handshake_timeout: connector.budgets.node_handshake,
        ..ClientOptions::default()
    }
}

// Fixed-width fields come first and the role last, so no field can run into another.
fn carrier_isolation_label(
    root: Digest,
    active_record: Digest,
    purpose: &[u8],
    role: &[u8],
) -> Vec<u8> {
    let mut isolation = b"harw:onion-rollover:carrier:v1\0".to_vec();
    isolation.extend(root);
    isolation.extend(active_record);
    isolation.extend(digest(purpose));
    isolation.extend(role);
    isolation
}

#[cfg(test)]
mod carrier_label_tests {
    use super::*;

    const ROOT: Digest = [1; 32];
    const RECORD: Digest = [2; 32];

    #[test]
    fn same_visit_keeps_the_current_label() {
        let mut expected = b"harw:onion-rollover:carrier:v1\0".to_vec();
        expected.extend(ROOT);
        expected.extend(RECORD);
        expected.extend(digest(b"purpose"));
        expected.extend(b"session");

        for _ in 0..2 {
            assert_eq!(
                carrier_isolation_label(ROOT, RECORD, b"purpose", b"session"),
                expected
            );
        }
    }

    #[test]
    fn different_visits_get_different_labels() {
        let base = carrier_isolation_label(ROOT, RECORD, b"purpose", b"session");
        for other in [
            carrier_isolation_label(ROOT, RECORD, b"other", b"session"),
            carrier_isolation_label(ROOT, [3; 32], b"purpose", b"session"),
            carrier_isolation_label([3; 32], RECORD, b"purpose", b"session"),
        ] {
            assert_ne!(base, other);
        }

        // Wake visits pair the caller's purpose with a fresh visit id.
        let first = [digest(b"purpose"), digest(b"visit-a")].concat();
        let second = [digest(b"purpose"), digest(b"visit-b")].concat();
        let plain = carrier_isolation_label(ROOT, RECORD, b"purpose", b"dod-wake");
        let first = carrier_isolation_label(ROOT, RECORD, &first, b"dod-wake");
        let second = carrier_isolation_label(ROOT, RECORD, &second, b"dod-wake");
        assert_ne!(first, second);
        assert_ne!(first, plain);
        assert_ne!(second, plain);
    }

    #[test]
    fn different_roles_get_different_labels() {
        let roles: [&[u8]; 12] = [
            b"session",
            b"files",
            b"dod-wake",
            b"dod",
            b"assistant-presentation",
            b"endpoint-diagnostics",
            b"harw.session-query.v1",
            b"harw.attachments.v1",
            b"harw.job-control.v1",
            b"harw.job-events.v1",
            b"harw.library.v1",
            b"harw.dod-action.v1",
        ];
        let labels = roles.map(|role| carrier_isolation_label(ROOT, RECORD, b"purpose", role));
        for (index, label) in labels.iter().enumerate() {
            assert!(IsolationScope::from_label(label).is_ok());
            for other in labels.iter().skip(index + 1) {
                assert_ne!(label, other);
            }
        }
    }
}
