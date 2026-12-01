//! Managed Arti carrier for an independently enrolled locator authority.

use std::fs::File;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};

use harw_node_transport::{empty_body, full_body};
use harw_onion::IsolationScope;
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    COMMITTED_PATH, CandidateChallenge, CandidateResponse, CommittedAck, Digest, HandoverState,
    MAX_ROLLOVER_MESSAGE, MAX_ROLLOVER_STATE, PROBE_PATH, RolloverPlane, STATE_PATH,
    SignedDecision, SignedOffer, VERSION, digest,
};
use http::{Request, StatusCode, header};
use http_body_util::{BodyExt, Limited};

use super::{
    ClientChannel, ClientOptions, ConnectCancellation, ConnectOptions, ConnectStage, Instant,
    NodeTransportClient, OnionConnector, RemoteConnection, SelectedPeer, checked_deadline, during,
    finish, verified_node_key,
};
use crate::channel_manager::{CarrierFence, ChannelKey, ClientChannelScope};
use crate::rollover::{
    PinRevision, PinSnapshot, RolloverEnrollment, RolloverError, RoutePinStore, locator,
};

type Result<T> = std::result::Result<T, RolloverError>;

#[cfg(any(feature = "terminal", feature = "operator-command"))]
mod dedicated;

/// Explicit opt-in owner of managed channels for one separately provisioned
/// client service. Its lifetime also owns the cross-process carrier lease.
pub struct ManagedOnionRollover {
    connector: OnionConnector,
    store: Arc<RoutePinStore>,
    active: Mutex<Option<ActivePin>>,
    probing: tokio::sync::Mutex<()>,
    _lease: File,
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
        self.validate_rollover_enrollment(store.enrollment())?;
        let lease = store.lease_carrier()?;
        store.current()?;
        Ok(ManagedOnionRollover {
            connector: self.clone(),
            store,
            active: Mutex::new(None),
            probing: tokio::sync::Mutex::new(()),
            _lease: lease,
        })
    }

    pub(crate) fn validate_rollover_enrollment(
        &self,
        enrollment: &RolloverEnrollment,
    ) -> Result<()> {
        if enrollment.scope.plane != RolloverPlane::Client
            || enrollment.scope.service != CLIENT_ONION_SERVICE
        {
            return Err(RolloverError::Unsupported);
        }
        require_pins(self, enrollment)
    }
}

impl ManagedOnionRollover {
    pub(crate) fn retire_current(&self) {
        self.retire(&mut self.active());
    }

    /// Confirm only a commit that already exists in the exact local journal.
    /// The original operation is read first so a lost response never starts a
    /// new activation. When absent, the fixed, idempotent ACK is submitted.
    pub async fn acknowledge_committed(
        &self,
        expected: PinRevision,
        cancellation: &ConnectCancellation,
    ) -> Result<bool> {
        let _one_probe = self
            .probing
            .try_lock()
            .map_err(|_| RolloverError::Conflict)?;
        let snapshot = self.store.current()?;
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
        let (mut transport, deadline) = connect_authenticated(
            &self.connector,
            enrollment,
            snapshot.active().locator(),
            isolation,
            cancellation,
        )
        .await?;
        let read = Request::get(ack.read_path()?)
            .header(header::HOST, "localhost")
            .body(empty_body())
            .map_err(|_| RolloverError::Probe)?;
        let receive = async {
            if receive_commit_ack(&mut transport, read, ack).await? {
                return Ok(());
            }
            if self.store.current()?.revision() != expected
                || self.connector.network_generation() != generation
            {
                return Err(RolloverError::Stale);
            }
            let body = serde_json::to_vec(ack).map_err(|_| RolloverError::Probe)?;
            let submit = Request::post(COMMITTED_PATH)
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(full_body(body))
                .map_err(|_| RolloverError::Probe)?;
            if !receive_commit_ack(&mut transport, submit, ack).await? {
                return Err(RolloverError::Probe);
            }
            Ok(())
        };
        during(ConnectStage::RolloverProbe, deadline, cancellation, receive).await??;
        if self.store.current()?.revision() != expected
            || self.connector.network_generation() != generation
        {
            return Err(RolloverError::Stale);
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
        let snapshot = self.store.current()?;
        if snapshot.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let candidate;
        let route = match source {
            HandoverSource::Active => snapshot.active().locator(),
            HandoverSource::StagedCandidate => {
                let offer = snapshot.pending().ok_or(RolloverError::Stale)?;
                if !offer.offer.is_live(crate::rollover::now_ms()?) {
                    return Err(RolloverError::Expired);
                }
                candidate = locator(&offer.offer.candidate)?;
                candidate.locator()
            }
        };
        let enrollment = self.store.enrollment();
        let mut isolation = b"harw:onion-rollover:state:v1\0".to_vec();
        isolation.extend(enrollment.root_digest);
        isolation.extend(snapshot.active_record());
        let isolation = IsolationScope::from_label(&isolation).map_err(|_| RolloverError::Probe)?;
        let (mut transport, deadline) =
            connect_authenticated(&self.connector, enrollment, route, isolation, cancellation)
                .await?;
        let request = Request::get(STATE_PATH)
            .header(header::HOST, "localhost")
            .body(empty_body())
            .map_err(|_| RolloverError::Probe)?;
        let response = async {
            let response = transport
                .send_request(request)
                .await
                .map_err(|_| RolloverError::Probe)?;
            match response.status() {
                StatusCode::NOT_FOUND => return Ok(None),
                StatusCode::OK => {}
                _ => return Err(RolloverError::Probe),
            }
            let bytes = Limited::new(response.into_body(), MAX_ROLLOVER_STATE)
                .collect()
                .await
                .map_err(|_| RolloverError::Probe)?
                .to_bytes();
            let state = HandoverState::from_wire(&bytes)?;
            enrollment.verify_handover(&state)?;
            Ok(Some(state))
        };
        let state = during(
            ConnectStage::RolloverProbe,
            deadline,
            cancellation,
            response,
        )
        .await??;
        if self.store.current()?.revision() != expected {
            return Err(RolloverError::Stale);
        }
        Ok(state)
    }

    /// Independently verify the exact staged offer over its candidate and
    /// deliver its authenticated stage observation. The primary is unchanged.
    pub async fn probe_staged(
        &self,
        expected: PinRevision,
        cancellation: &ConnectCancellation,
    ) -> Result<()> {
        let _one_probe = self
            .probing
            .try_lock()
            .map_err(|_| RolloverError::Conflict)?;
        let snapshot = self.store.current()?;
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
            cancellation,
        )
        .await?;
        proof.require_live(
            self.store.enrollment().root_digest,
            expected,
            pending.offer.commitment()?,
        )?;
        if cancellation.is_cancelled()
            || self.store.current()?.revision() != expected
            || self.connector.network_generation() != proof.network
        {
            return Err(RolloverError::Stale);
        }
        Ok(())
    }

    /// Read the actual durable primary and require scoped upgrade provenance
    /// on newer Session publications before admitting the hello.
    pub async fn acquire_channel(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Arc<RemoteConnection>> {
        let label = match channel {
            ClientChannel::Session => b"session".as_slice(),
            ClientChannel::Files => b"files".as_slice(),
            ClientChannel::Dod => b"dod".as_slice(),
            _ => return Err(RolloverError::Unsupported),
        };
        let enrollment = self.store.enrollment();
        require_pins(&self.connector, enrollment)?;
        let (snapshot, fence) = self.active_route()?;
        let locator = snapshot.active().clone();
        let scope = &enrollment.scope;
        let channel_scope = ClientChannelScope {
            profile_revision: NonZeroU64::new(scope.enrollment_revision)
                .ok_or(RolloverError::Scope)?,
            locator_generation: locator.generation(),
            network_generation: self.connector.network_generation(),
            purpose,
        };
        let key = ChannelKey::client(
            scope.recipient_fingerprint,
            enrollment.peer.clone(),
            scope.transport_fingerprint,
            locator.locator().clone(),
            channel,
            channel_scope,
            &options,
        )
        .map_err(|_| RolloverError::Invalid)?
        .for_carrier(fence.clone());
        let mut isolation = b"harw:onion-rollover:carrier:v1\0".to_vec();
        isolation.extend(enrollment.root_digest);
        isolation.extend(snapshot.active_record());
        isolation.extend(digest(purpose));
        isolation.extend(label);
        let isolation =
            IsolationScope::from_label(&isolation).map_err(|_| RolloverError::Invalid)?;
        let connector = self.connector.clone();
        let node = enrollment.peer.clone();
        let fingerprint = scope.transport_fingerprint;
        self.connector
            .channels
            .acquire(key, deadline, cancellation, move |cancel| {
                let connector = connector.clone();
                let node = node.clone();
                let locator = locator.clone();
                let options = options.clone();
                let lifetime = fence.liveness();
                async move {
                    let io = connector
                        .client
                        .dial_isolated(locator.locator(), isolation, dial_budget(&connector)?)
                        .await
                        .map_err(super::onion_failure)?;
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
            .await
            .map_err(RolloverError::Connect)
    }

    /// Commit only after a fresh candidate probe over this carrier's own
    /// Arti client. The old scoped channels retire before a possible write.
    pub async fn commit(
        &self,
        expected: PinRevision,
        decision: SignedDecision,
        cancellation: &ConnectCancellation,
    ) -> Result<PinSnapshot> {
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
            cancellation,
        )
        .await?;
        let network = proof.network;
        let mut active = self.active();
        self.store.commit(expected, decision, proof, || {
            if cancellation.is_cancelled() || self.connector.network_generation() != network {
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

async fn receive_commit_ack(
    transport: &mut NodeTransportClient,
    request: Request<harw_node_transport::NodeBody>,
    expected: &CommittedAck,
) -> Result<bool> {
    let response = transport
        .send_request(request)
        .await
        .map_err(|_| RolloverError::Probe)?;
    match response.status() {
        StatusCode::NOT_FOUND => return Ok(false),
        StatusCode::OK => {}
        _ => return Err(RolloverError::Probe),
    }
    let bytes = Limited::new(response.into_body(), MAX_ROLLOVER_MESSAGE)
        .collect()
        .await
        .map_err(|_| RolloverError::Probe)?
        .to_bytes();
    if CommittedAck::from_wire(&bytes)? != *expected {
        return Err(RolloverError::Probe);
    }
    Ok(true)
}

impl Drop for ManagedOnionRollover {
    fn drop(&mut self) {
        self.retire(&mut self.active());
    }
}

/// A live connection and its exact verified reservation. Only the Arti
/// probe in this module can construct it.
pub(crate) struct CandidateProof {
    transport: NodeTransportClient,
    root: Digest,
    revision: PinRevision,
    offer: Digest,
    network: NonZeroU64,
    deadline: Instant,
}

impl CandidateProof {
    pub(crate) fn require_live(
        &self,
        root: Digest,
        revision: PinRevision,
        offer: Digest,
    ) -> Result<()> {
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
    connector: &OnionConnector,
    enrollment: &RolloverEnrollment,
    revision: PinRevision,
    pending: &SignedOffer,
    cancellation: &ConnectCancellation,
) -> Result<CandidateProof> {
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
        cancellation,
    )
    .await?;

    let body = serde_json::to_vec(&expected).map_err(|_| RolloverError::Probe)?;
    let request = Request::post(PROBE_PATH)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(full_body(body))
        .map_err(|_| RolloverError::Probe)?;
    let response = async {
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
        CandidateResponse::verify_wire(&bytes, &expected).map_err(|_| RolloverError::Probe)
    };
    during(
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
    Ok(CandidateProof {
        transport,
        root: enrollment.root_digest,
        revision,
        offer,
        network,
        deadline,
    })
}

async fn connect_authenticated(
    connector: &OnionConnector,
    enrollment: &RolloverEnrollment,
    target: &harw_onion::OnionLocator,
    isolation: IsolationScope,
    cancellation: &ConnectCancellation,
) -> Result<(NodeTransportClient, Instant)> {
    require_pins(connector, enrollment)?;
    let budget = dial_budget(connector)?;
    let dial_deadline = checked_deadline(Instant::now(), budget)?;
    let stream = during(
        ConnectStage::Dial,
        dial_deadline,
        cancellation,
        connector.client.dial_isolated(target, isolation, budget),
    )
    .await?
    .map_err(super::onion_failure)?;
    let options = transport_options(connector);
    let deadline = checked_deadline(Instant::now(), options.handshake_timeout)?;
    let transport = during(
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
    .await?
    .map_err(super::node_failure)?;
    require_pins(connector, enrollment)?;
    if verified_node_key(&transport, &enrollment.peer)
        != Some(enrollment.scope.transport_fingerprint)
    {
        return Err(RolloverError::Probe);
    }
    Ok((transport, deadline))
}

fn require_pins(connector: &OnionConnector, enrollment: &RolloverEnrollment) -> Result<()> {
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

fn dial_budget(
    connector: &OnionConnector,
) -> std::result::Result<std::time::Duration, super::ConnectFailure> {
    connector
        .budgets
        .bootstrap
        .checked_add(connector.budgets.dial)
        .ok_or_else(|| {
            super::ConnectFailure::new(
                ConnectStage::Configuration,
                super::ConnectFailureKind::Configuration,
            )
        })
}

fn transport_options(connector: &OnionConnector) -> ClientOptions {
    ClientOptions {
        handshake_timeout: connector.budgets.node_handshake,
        ..ClientOptions::default()
    }
}
