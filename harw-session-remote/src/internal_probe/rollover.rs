//! Installed Agent recipient for the ServiceHandshake plane. This module
//! owns only the physical locator, never a business role or session grant.

use std::{fs::File, path::Path};

use harw_node_transport::full_body;
use harw_protocol::onion_rollover::{
    COMMITTED_PATH, CandidateChallenge, CandidateResponse, CommittedAck, DecisionKind, Digest,
    HandoverState, INTERNAL_STAGE_QUERY, INTERNAL_STAGED_QUERY, MAX_ROLLOVER_MESSAGE, PROBE_PATH,
    RolloverPlane, SignedDecision, SignedOffer, VERSION, handover_state_path,
};

use super::*;
use crate::rollover::{
    CheckpointOwner, PinCheckpoint, PinMount, PinRevision, PinSnapshot, RecoveryBundle,
    RolloverEnrollment, RolloverError as Error, RoutePinStore, locator, now_ms, retain_checkpoint,
};

type Result<T> = std::result::Result<T, Error>;

/// Retains an exclusive carrier lease and the independent owner across
/// verification, durable pin changes, stage delivery and ACK readback.
pub struct InternalRecipient {
    store: RoutePinStore,
    owner: Arc<dyn CheckpointOwner>,
    retained: PinCheckpoint,
    _lease: File,
}

/// No receipt is inferred from progress counters in the imported handover.
pub struct InternalRecipientStatus {
    pub snapshot: PinSnapshot,
    pub stage_confirmed: bool,
    pub confirmed_commit: Option<CommittedAck>,
}

/// Private construction binds the final, authenticated publication to the
/// exact pre-write revision and the two independently verified records.
pub(crate) struct InternalCommitProof<'a> {
    channel: &'a NodeTransportClient,
    root: Digest,
    revision: PinRevision,
    offer: Digest,
    decision: Digest,
}

impl InternalCommitProof<'_> {
    pub(crate) fn require_live(
        self,
        root: Digest,
        revision: PinRevision,
        offer: Digest,
        decision: Digest,
    ) -> Result<()> {
        if self.root != root
            || self.revision != revision
            || self.offer != offer
            || self.decision != decision
        {
            return Err(Error::Stale);
        }
        live(self.channel)
    }
}

impl InternalRecipient {
    /// Provision is explicit. Missing independent custody never resets an
    /// existing journal. A pending WAL needs explicit reconciliation.
    pub fn mount(
        root: &Path,
        enrollment: RolloverEnrollment,
        owner: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<Self> {
        if enrollment.scope().plane != RolloverPlane::Internal
            || enrollment.scope().service == harw_protocol::channel::CLIENT_ONION_SERVICE
        {
            return Err(Error::Scope);
        }
        let prior = owner.current(enrollment.scope())?;
        let store = match prior {
            Some(floor) => RoutePinStore::open(root, enrollment, floor)?,
            None if mode == PinMount::ProvisionIfAbsent => {
                RoutePinStore::provision(root, enrollment)?
            }
            None => return Err(Error::Checkpoint),
        };
        let (lease, snapshot) =
            store.lease_carrier_snapshot(mode == PinMount::ReconcileExisting)?;
        let retained = snapshot.checkpoint();
        if mode != PinMount::ReconcileExisting
            && prior.is_some_and(|checkpoint| checkpoint != retained)
        {
            return Err(Error::Checkpoint);
        }
        retain_checkpoint(store.enrollment().scope(), owner.as_ref(), prior, retained)?;
        let mounted = Self {
            store,
            owner,
            retained,
            _lease: lease,
        };
        mounted.current()?;
        Ok(mounted)
    }

    fn floor(&self, expected: PinCheckpoint) -> Result<()> {
        if expected != self.retained
            || self.owner.current(self.store.enrollment().scope())? != Some(expected)
        {
            return Err(Error::Checkpoint);
        }
        Ok(())
    }

    /// Reopen the signed state, rechecking floor and live owner on every use.
    pub fn current(&self) -> Result<PinSnapshot> {
        let snapshot = self.store.current()?;
        self.floor(snapshot.checkpoint())?;
        Ok(snapshot)
    }

    fn check(&self, snapshot: &PinSnapshot) -> Result<()> {
        if self.current()?.revision() != snapshot.revision() {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn retain(&mut self, snapshot: PinSnapshot) -> Result<PinSnapshot> {
        let next = snapshot.checkpoint();
        retain_checkpoint(
            self.store.enrollment().scope(),
            self.owner.as_ref(),
            Some(self.retained),
            next,
        )?;
        self.retained = next;
        self.check(&snapshot)?;
        Ok(snapshot)
    }

    /// Import exactly one independently delivered offer, Commit or Abort.
    /// A signed Commit only prepares recovery until live proof is obtained.
    pub fn ingest(&mut self, state: &HandoverState) -> Result<PinSnapshot> {
        self.store.enrollment().verify_handover(state)?;
        if let Some(decision) = &state.decision {
            return self.apply(&[(state.offer.clone(), decision.clone())]);
        }
        let current = self.current()?;
        let staged = self.store.stage(current.revision(), state.offer.clone())?;
        self.retain(staged)
    }

    /// Prepare a complete authenticated prefix. Only the last committed
    /// candidate is ever dialled, even across intervening signed Aborts.
    pub fn recover(&mut self, bundle: &RecoveryBundle) -> Result<PinSnapshot> {
        self.apply(bundle.transitions())
    }

    fn apply(&mut self, chain: &[(SignedOffer, SignedDecision)]) -> Result<PinSnapshot> {
        let current = self.current()?;
        let revision = current.revision();
        let suffix = self.store.recovery_suffix(revision, chain)?;
        if suffix.is_empty() {
            return Ok(current);
        }
        self.check(&current)?;
        let next = if suffix
            .iter()
            .any(|(_, d)| matches!(d.decision.kind, DecisionKind::Commit { .. }))
        {
            self.store.stage_recovery(revision, suffix, || {})?
        } else {
            self.store.replay_aborted(revision, suffix)?
        };
        self.retain(next)
    }

    /// One bounded visit. Cancellation cannot publish a stage or ACK before
    /// its corresponding local journal and independent checkpoint are durable.
    pub async fn synchronize(
        &mut self,
        dialer: &InternalProbeDialer<'_>,
        local: &LocalNode,
        timeout: Duration,
        cancellation: &ConnectCancellation,
    ) -> Result<InternalRecipientStatus> {
        let enrollment = self.store.enrollment();
        if local.identity.public_key != enrollment.recipient_key
            || local.identity.node_id.as_str() != enrollment.scope.recipient_node
            || timeout.is_zero()
            || timeout > Duration::from_secs(120)
        {
            return Err(Error::Scope);
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(Error::Probe),
            result = tokio::time::timeout(timeout, self.visit(dialer,local,timeout)) => result.map_err(|_| Error::Probe)?,
        }
    }

    async fn visit(
        &mut self,
        dialer: &InternalProbeDialer<'_>,
        local: &LocalNode,
        timeout: Duration,
    ) -> Result<InternalRecipientStatus> {
        let mut current = self.current()?;
        if !current.is_recovering()
            && let Some(signed) = current.pending().cloned()
        {
            let candidate = locator(&signed.offer.candidate)?;
            let (mut channel, _) = self.connect(dialer, local, &candidate, timeout).await?;
            self.check(&current)?;
            let path = handover_state_path(signed.offer.commitment()?);
            match exchange(&mut channel, &path, None).await? {
                (StatusCode::OK, bytes) => {
                    let decision = SignedDecision::from_wire(&bytes)?;
                    if !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
                        return Err(Error::Invalid);
                    }
                    self.check(&current)?;
                    current = self.apply(&[(signed, decision)])?;
                }
                (StatusCode::NOT_FOUND, bytes) if bytes.is_empty() => {
                    if !signed.offer.is_live(now_ms()?) {
                        return Err(Error::Expired);
                    }
                    if let Some(proof) = &current.internal_stage {
                        self.check(&current)?;
                        stage_receipt(&mut channel, proof, true).await?;
                    } else {
                        // Only a new stage requires both live publications.
                        // A pending recipient can still recover on a promoted
                        // successor after the predecessor has disappeared.
                        drop(channel);
                        let (mut prior, target) = self
                            .connect(dialer, local, current.active(), timeout)
                            .await?;
                        probe_transport(&mut prior, &target)
                            .await
                            .map_err(|_| Error::Probe)?;
                        let (mut channel, _) =
                            self.connect(dialer, local, &candidate, timeout).await?;
                        let proof =
                            challenge(&mut channel, &signed, self.store.enrollment().root_digest)
                                .await?;
                        self.check(&current)?;
                        live(&prior)?;
                        live(&channel)?;
                        let staged = self
                            .store
                            .retain_internal_probe(current.revision(), proof.clone())?;
                        current = self.retain(staged)?;
                        live(&prior)?;
                        if !signed.offer.is_live(now_ms()?) {
                            return Err(Error::Expired);
                        }
                        stage_receipt(&mut channel, &proof, false).await?;
                    }
                    self.check(&current)?;
                    return Ok(InternalRecipientStatus {
                        snapshot: current,
                        stage_confirmed: true,
                        confirmed_commit: None,
                    });
                }
                _ => return Err(Error::Probe),
            }
        }
        let (offer, decision) = if current.is_recovering() {
            self.store.recovery_transition(current.revision())?
        } else if current.committed.is_some() {
            self.store.last_internal_commit(current.revision())?
        } else {
            return Ok(InternalRecipientStatus {
                snapshot: current,
                stage_confirmed: false,
                confirmed_commit: None,
            });
        };
        let candidate = locator(&offer.offer.candidate)?;
        let (mut channel, target) = self.connect(dialer, local, &candidate, timeout).await?;
        let ready = probe_transport(&mut channel, &target)
            .await
            .map_err(|_| Error::Probe)?;
        let root = self.store.enrollment().root_digest;
        let response = challenge(&mut channel, &offer, root).await?;
        if response.publication_generation != ready.publication_generation {
            return Err(Error::Probe);
        }
        self.check(&current)?;
        if current.is_recovering() {
            let revision = current.revision();
            let proof = InternalCommitProof {
                channel: &channel,
                root,
                revision,
                offer: offer.offer.commitment()?,
                decision: decision.decision.commitment()?,
            };
            let committed = self
                .store
                .finish_internal_recovery(revision, proof, |floor| self.floor(floor))?;
            current = self.retain(committed)?;
        }
        let ack = CommittedAck::from_transition(&offer.offer, &decision.decision, root)?;
        if current.committed.as_ref() != Some(&ack)
            || current.active() != &candidate
            || current.active_record() != ack.decision_digest
        {
            return Err(Error::Conflict);
        }
        self.confirm(&current, &mut channel, &ack).await?;
        Ok(InternalRecipientStatus {
            snapshot: current,
            stage_confirmed: false,
            confirmed_commit: Some(ack),
        })
    }

    async fn connect(
        &self,
        dialer: &InternalProbeDialer<'_>,
        local: &LocalNode,
        version: &LocatorVersion,
        timeout: Duration,
    ) -> Result<(NodeTransportClient, InternalProbeTarget)> {
        self.floor(self.retained)?;
        let enrollment = self.store.enrollment();
        let target = InternalProbeTarget::new(
            OnionServiceId::new(enrollment.scope.service.clone()).map_err(|_| Error::Scope)?,
            version.clone(),
            enrollment.peer.clone(),
            enrollment.remote_key.clone(),
        )
        .map_err(|_| Error::Scope)?;
        let mut label = b"harw.agent-internal.rollover/v1\0".to_vec();
        label.extend_from_slice(&enrollment.root_digest);
        label.extend_from_slice(&version.generation().get().to_be_bytes());
        let isolation = IsolationScope::from_label(&label).map_err(|_| Error::Scope)?;
        let io = dialer
            .dial(version.locator(), isolation, timeout)
            .await
            .map_err(|_| Error::Probe)?;
        self.floor(self.retained)?;
        let channel = authenticate_transport(io, &target, local)
            .await
            .map_err(|_| Error::Probe)?;
        live(&channel)?;
        self.floor(self.retained)?;
        Ok((channel, target))
    }

    async fn confirm(
        &self,
        current: &PinSnapshot,
        channel: &mut NodeTransportClient,
        ack: &CommittedAck,
    ) -> Result<()> {
        let lookup = ack.read_path()?;
        self.check(current)?;
        // A restart always starts with an exact lookup. Ambiguous writes
        // never cause a second POST during this visit.
        match exchange(channel, &lookup, None)
            .await
            .map_err(|_| Error::CommitUnconfirmed)?
        {
            (StatusCode::NO_CONTENT, bytes) if bytes.is_empty() => return self.check(current),
            (StatusCode::NOT_FOUND, bytes) if bytes.is_empty() => {}
            _ => return Err(Error::CommitUnconfirmed),
        }
        let bytes = serde_json::to_vec(ack).map_err(|_| Error::Invalid)?;
        self.check(current)?;
        require_receipt(channel, COMMITTED_PATH, Some(bytes))
            .await
            .map_err(|_| Error::CommitUnconfirmed)?;
        self.check(current)?;
        require_receipt(channel, &lookup, None)
            .await
            .map_err(|_| Error::CommitUnconfirmed)?;
        self.check(current)
    }
}

fn live(channel: &NodeTransportClient) -> Result<()> {
    if !channel
        .owner_process_channel_binding()
        .is_some_and(|binding| binding.is_dialer() && binding.is_live())
    {
        return Err(Error::Probe);
    }
    Ok(())
}

async fn challenge(
    channel: &mut NodeTransportClient,
    signed: &SignedOffer,
    root: Digest,
) -> Result<CandidateResponse> {
    let offer = &signed.offer;
    let mut nonce = [0; 32];
    aws_lc_rs::rand::fill(&mut nonce).map_err(|_| Error::Probe)?;
    let challenge = CandidateChallenge {
        version: VERSION,
        scope: offer.scope.clone(),
        candidate: offer.candidate.clone(),
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        probe_nonce: offer.probe_nonce,
        staged_checkpoint: offer.staged_checkpoint(root)?,
        challenge: nonce,
    };
    let bytes = serde_json::to_vec(&challenge).map_err(|_| Error::Invalid)?;
    let (status, response) = exchange(channel, PROBE_PATH, Some(bytes)).await?;
    if status != StatusCode::OK {
        return Err(Error::Probe);
    }
    CandidateResponse::verify_wire(&response, &challenge)?;
    serde_json::from_slice(&response).map_err(|_| Error::Invalid)
}

async fn stage_receipt(
    channel: &mut NodeTransportClient,
    proof: &CandidateResponse,
    read: bool,
) -> Result<()> {
    let query = if read {
        INTERNAL_STAGED_QUERY
    } else {
        INTERNAL_STAGE_QUERY
    };
    let body = serde_json::to_vec(proof).map_err(|_| Error::Invalid)?;
    require_receipt(channel, &format!("{PROBE_PATH}?{query}"), Some(body))
        .await
        .map_err(|_| Error::StageUnconfirmed)
}

async fn require_receipt(
    channel: &mut NodeTransportClient,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<()> {
    match exchange(channel, path, body).await? {
        (StatusCode::NO_CONTENT, bytes) if bytes.is_empty() => Ok(()),
        _ => Err(Error::Probe),
    }
}

async fn exchange(
    channel: &mut NodeTransportClient,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<(StatusCode, Vec<u8>)> {
    live(channel)?;
    let request = match body {
        Some(bytes) if bytes.len() <= MAX_ROLLOVER_MESSAGE => Request::post(path)
            .header(http::header::HOST, "localhost")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(full_body(bytes)),
        Some(_) => return Err(Error::Invalid),
        None => Request::get(path)
            .header(http::header::HOST, "localhost")
            .body(empty_body()),
    }
    .map_err(|_| Error::Invalid)?;
    let response = channel
        .send_request(request)
        .await
        .map_err(|_| Error::Probe)?;
    let status = response.status();
    if response
        .headers()
        .contains_key(http::header::CONTENT_ENCODING)
        || response.headers().contains_key(http::header::UPGRADE)
        || (status == StatusCode::OK
            && response.headers().get(http::header::CONTENT_TYPE)
                != Some(&http::HeaderValue::from_static("application/json")))
    {
        return Err(Error::Probe);
    }
    let body = Limited::new(response.into_body(), MAX_ROLLOVER_MESSAGE)
        .collect()
        .await
        .map_err(|_| Error::Probe)?;
    if body.trailers().is_some() {
        return Err(Error::Probe);
    }
    live(channel)?;
    Ok((status, body.to_bytes().to_vec()))
}
