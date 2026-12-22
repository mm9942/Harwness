//! Signed address chain of the Fleet Hub. The Hub publishes and pushes, every
//! peer keeps its own durable pins and reaches a candidate itself before it
//! counts as ready. The paired genesis address stays the Hub's identity; only
//! the dialled and the published address move.

use std::{
    fs::File,
    future::Future,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair};
use harw_protocol::onion_rollover::{
    CandidateChallenge, CandidateResponse, HubAddressReply, HubAddressRequest,
    MAX_OFFER_LIFETIME_MS, RouteDecision, RouteOffer, VERSION,
};

use super::*;

type Step = (SignedOffer, SignedDecision);

/// One leased pin journal with its independent floor. The view equals the
/// durable image as long as it is settled, because the lease is exclusive.
struct Journal {
    store: RoutePinStore,
    checkpoints: Arc<dyn CheckpointOwner>,
    view: Mutex<View>,
    _lease: File,
}

struct View {
    retained: PinCheckpoint,
    snapshot: PinSnapshot,
    decided: Vec<Step>,
    settled: bool,
}

impl Journal {
    fn mount(
        path: &Path,
        enrollment: RolloverEnrollment,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<Self> {
        enrollment.require_fleet_hub()?;
        let prior = checkpoints.current(enrollment.scope())?;
        let store = match prior {
            Some(floor) => RoutePinStore::open(path, enrollment, floor)?,
            None if mode == PinMount::ProvisionIfAbsent => {
                RoutePinStore::provision(path, enrollment)?
            }
            None => return Err(RolloverError::Checkpoint),
        };
        let (lease, _) = store.lease_carrier_snapshot(mode == PinMount::ReconcileExisting)?;
        let (snapshot, decided) = store.decided()?;
        let retained = snapshot.checkpoint();
        retain_checkpoint(
            store.enrollment().scope(),
            checkpoints.as_ref(),
            prior,
            retained,
        )?;
        Ok(Self {
            store,
            checkpoints,
            view: Mutex::new(View {
                retained,
                snapshot,
                decided,
                settled: true,
            }),
            _lease: lease,
        })
    }

    fn view(&self) -> Result<MutexGuard<'_, View>> {
        let view = self.view.lock().map_err(|_| RolloverError::Storage)?;
        if !view.settled {
            return Err(RolloverError::OutcomeUncertain);
        }
        Ok(view)
    }

    fn apply(
        &self,
        view: &mut View,
        change: impl FnOnce(&RoutePinStore, PinRevision) -> Result<PinSnapshot>,
    ) -> Result<()> {
        if self.checkpoints.current(self.store.enrollment().scope())? != Some(view.retained) {
            return Err(RolloverError::Checkpoint);
        }
        let written = change(&self.store, view.snapshot.revision());
        if matches!(written, Err(RolloverError::OutcomeUncertain)) {
            view.settled = false;
        }
        written?;
        self.refresh(view)
            .map_err(|_| RolloverError::OutcomeUncertain)
    }

    /// Adopt the durable image and advance the floor behind it.
    fn refresh(&self, view: &mut View) -> Result<()> {
        view.settled = false;
        let (snapshot, decided) = self.store.decided()?;
        let next = snapshot.checkpoint();
        retain_checkpoint(
            self.store.enrollment().scope(),
            self.checkpoints.as_ref(),
            Some(view.retained),
            next,
        )?;
        *view = View {
            retained: next,
            snapshot,
            decided,
            settled: true,
        };
        Ok(())
    }

    /// Settle an interrupted write on the original image. Nothing is signed,
    /// probed or written again.
    fn reconcile(&self) -> Result<()> {
        let mut view = self.view.lock().map_err(|_| RolloverError::Storage)?;
        view.settled = false;
        self.store.reconcile()?;
        self.refresh(&mut view)
    }
}

fn is_commit(decision: &SignedDecision) -> bool {
    matches!(decision.decision.kind, DecisionKind::Commit { .. })
}

/// Hub side: the only holder of the address key.
pub struct HubAddressController {
    journal: Journal,
    key: PqdsaKeyPair,
}

impl HubAddressController {
    /// Opening without a floor is possible only for an explicit provisioning.
    ///
    /// # Errors
    /// Refuses a key that is not the enrolled authority, a foreign scope and a
    /// journal that differs from its independent floor.
    pub fn mount(
        path: &Path,
        enrollment: RolloverEnrollment,
        key: PqdsaKeyPair,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<Self> {
        if digest(key.public_key().as_ref()) != enrollment.authority.fingerprint {
            return Err(RolloverError::Scope);
        }
        Ok(Self {
            journal: Journal::mount(path, enrollment, checkpoints, mode)?,
            key,
        })
    }

    /// Reserve and sign the next generation once. An identical pending
    /// candidate is returned unchanged, whatever lifetime is asked for.
    ///
    /// # Errors
    /// Refuses another pending candidate, a reused address and a lifetime
    /// outside the offer limit.
    pub fn reserve(&self, candidate: &OnionLocator, lifetime: Duration) -> Result<PinSnapshot> {
        self.reserve_at(candidate, lifetime, now_ms()?)
    }

    pub(super) fn reserve_at(
        &self,
        candidate: &OnionLocator,
        lifetime: Duration,
        now_ms: u64,
    ) -> Result<PinSnapshot> {
        let mut view = self.journal.view()?;
        let candidate = candidate.to_string();
        if let Some(pending) = view.snapshot.pending() {
            return if pending.offer.candidate.locator == candidate {
                Ok(view.snapshot.clone())
            } else {
                Err(RolloverError::Conflict)
            };
        }
        if view.decided.len() >= HISTORY_LIMIT {
            return Err(RolloverError::Capacity);
        }
        let lifetime = u64::try_from(lifetime.as_millis())
            .ok()
            .filter(|lifetime| (1..=MAX_OFFER_LIFETIME_MS).contains(lifetime))
            .ok_or(RolloverError::Invalid)?;
        let mut rotation_id = [0; 16];
        let mut probe_nonce = [0; 32];
        aws_lc_rs::rand::fill(&mut rotation_id).map_err(|_| RolloverError::Storage)?;
        aws_lc_rs::rand::fill(&mut probe_nonce).map_err(|_| RolloverError::Storage)?;
        let snapshot = &view.snapshot;
        let offer = RouteOffer {
            version: VERSION,
            scope: self.journal.store.enrollment().scope().clone(),
            prior: RouteVersion {
                generation: snapshot.active().generation().get(),
                locator: snapshot.active().locator().to_string(),
            },
            prior_record: snapshot.active_record(),
            prior_lineage: snapshot.lineage(),
            prior_high_water: snapshot.high_water().get(),
            candidate: RouteVersion {
                generation: snapshot
                    .high_water()
                    .next()
                    .map_err(|_| RolloverError::Capacity)?
                    .get(),
                locator: candidate,
            },
            rotation_id,
            probe_nonce,
            not_before_ms: now_ms,
            expires_at_ms: now_ms.checked_add(lifetime).ok_or(RolloverError::Invalid)?,
        };
        let signed = SignedOffer {
            signature: self.sign(&offer.transcript()?)?,
            offer,
        };
        self.journal.apply(&mut view, |store, revision| {
            store.stage_at(revision, signed, now_ms)
        })?;
        Ok(view.snapshot.clone())
    }

    /// Make the exact pending candidate the active address. Repeating it for
    /// the already committed offer returns the stored result.
    ///
    /// # Errors
    /// Refuses an expired offer, which can only be aborted, and an offer that
    /// already has another decision.
    pub fn commit(
        &self,
        expected: PinRevision,
        offer: Digest,
        drain: Duration,
    ) -> Result<PinSnapshot> {
        self.decide_at(expected, offer, Some(drain), now_ms()?)
    }

    /// Close the exact pending candidate. Its address stays consumed.
    ///
    /// # Errors
    /// Refuses an offer that already has another decision.
    pub fn abort(&self, expected: PinRevision, offer: Digest) -> Result<PinSnapshot> {
        self.decide_at(expected, offer, None, now_ms()?)
    }

    pub(super) fn decide_at(
        &self,
        expected: PinRevision,
        offer: Digest,
        drain: Option<Duration>,
        now_ms: u64,
    ) -> Result<PinSnapshot> {
        let mut view = self.journal.view()?;
        if let Some((_, known)) = view
            .decided
            .iter()
            .find(|(_, known)| known.decision.offer_digest == offer)
        {
            return if is_commit(known) == drain.is_some() {
                Ok(view.snapshot.clone())
            } else {
                Err(RolloverError::Conflict)
            };
        }
        if view.snapshot.revision() != expected {
            return Err(RolloverError::Stale);
        }
        let pending = view
            .snapshot
            .pending()
            .cloned()
            .ok_or(RolloverError::Stale)?;
        if pending.offer.commitment()? != offer {
            return Err(RolloverError::Stale);
        }
        let kind = match drain {
            Some(drain) => {
                if !pending.offer.is_live(now_ms) {
                    return Err(RolloverError::Expired);
                }
                let drain =
                    u64::try_from(drain.as_millis()).map_err(|_| RolloverError::Invalid)?;
                DecisionKind::Commit {
                    drain_until_ms: now_ms.checked_add(drain).ok_or(RolloverError::Invalid)?,
                }
            }
            None => DecisionKind::Abort,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer,
            rotation_id: pending.offer.rotation_id,
            candidate_generation: pending.offer.candidate.generation,
            decided_at_ms: now_ms,
            // Generations of one chain only grow, and each has one decision.
            decision_epoch: pending.offer.candidate.generation,
            kind,
        };
        let signed = SignedDecision {
            signature: self.sign(&decision.transcript()?)?,
            decision,
        };
        let retained = view.retained;
        self.journal.apply(&mut view, |store, revision| {
            store.append_decided(revision, pending, signed, now_ms, |before| {
                same_floor(before, retained)
            })
        })?;
        Ok(view.snapshot.clone())
    }

    /// Settle an interrupted write on its original image.
    ///
    /// # Errors
    /// Stays closed while the durable image is neither the state before nor
    /// the state after that write.
    pub fn reconcile(&self) -> Result<()> {
        self.journal.reconcile()
    }

    /// # Errors
    /// Fails while a write is unsettled.
    pub fn snapshot(&self) -> Result<PinSnapshot> {
        Ok(self.journal.view()?.snapshot.clone())
    }

    /// # Errors
    /// Fails while a write is unsettled.
    pub fn active(&self) -> Result<(LocatorGeneration, OnionLocator)> {
        let view = self.journal.view()?;
        let active = view.snapshot.active();
        Ok((active.generation(), active.locator().clone()))
    }

    /// # Errors
    /// Fails while a write is unsettled.
    pub fn pending(&self) -> Result<Option<SignedOffer>> {
        Ok(self.journal.view()?.snapshot.pending().cloned())
    }

    /// What a peer reports once it reached this exact offer's candidate.
    ///
    /// # Errors
    /// Refuses a malformed offer.
    pub fn staged_checkpoint(&self, offer: &SignedOffer) -> Result<Digest> {
        let root = self.journal.store.enrollment().root_digest;
        Ok(offer.offer.staged_checkpoint(root)?)
    }

    /// The address replaced by the last commit, until its drain ends.
    ///
    /// # Errors
    /// Fails while a write is unsettled.
    pub fn draining(&self, now_ms: u64) -> Result<Option<(LocatorGeneration, OnionLocator, u64)>> {
        let view = self.journal.view()?;
        for (offer, decision) in view.decided.iter().rev() {
            if let DecisionKind::Commit { drain_until_ms } = decision.decision.kind {
                if now_ms >= drain_until_ms {
                    return Ok(None);
                }
                let prior = locator(&offer.offer.prior)?;
                return Ok(Some((
                    prior.generation(),
                    prior.locator().clone(),
                    drain_until_ms,
                )));
            }
        }
        Ok(None)
    }

    /// Whether the peer applied everything this Hub decided.
    ///
    /// # Errors
    /// Fails while a write is unsettled.
    pub fn is_current(&self, reply: &HubAddressReply) -> Result<bool> {
        let view = self.journal.view()?;
        Ok(reply.lineage == view.snapshot.lineage()
            && reply.active_generation == view.snapshot.active().generation().get())
    }

    /// Everything the peer still misses, in order: decisions first, then the
    /// pending offer.
    ///
    /// # Errors
    /// An unknown lineage or a peer ahead of this chain is an error and never
    /// a reset. Such a peer is not ready.
    pub fn next_steps(&self, reply: &HubAddressReply) -> Result<Vec<HubAddressRequest>> {
        reply.validate()?;
        let view = self.journal.view()?;
        let enrollment = self.journal.store.enrollment();
        let mut lineage = enrollment.root_digest;
        let mut active = enrollment.root.generation;
        let mut high_water = enrollment.genesis_high_water.get();
        let mut missing = view.decided.as_slice();
        while lineage != reply.lineage {
            let ((offer, decision), rest) = missing.split_first().ok_or(RolloverError::Stale)?;
            missing = rest;
            lineage = decision.decision.commitment()?;
            high_water = offer.offer.candidate.generation;
            if is_commit(decision) {
                active = high_water;
            }
        }
        let pending = view.snapshot.pending();
        let staged = (!missing.is_empty() || pending.is_some())
            && high_water.checked_add(1) == Some(reply.high_water);
        if reply.active_generation != active || (reply.high_water != high_water && !staged) {
            return Err(RolloverError::Stale);
        }
        let newest = view
            .decided
            .iter()
            .rev()
            .find(|(_, decision)| is_commit(decision))
            .map(|(_, decision)| decision.decision.offer_digest);
        let mut steps: Vec<_> = missing
            .iter()
            .map(|(offer, decision)| HubAddressRequest::Decision {
                offer: offer.clone(),
                decision: decision.clone(),
                superseded: is_commit(decision) && Some(decision.decision.offer_digest) != newest,
            })
            .collect();
        steps.extend(
            pending
                .cloned()
                .map(|offer| HubAddressRequest::Offer { offer }),
        );
        Ok(steps)
    }

    /// Answer a peer's reachability probe on the publication that carried it.
    /// Only the pending candidate and the newest commit are ever confirmed.
    ///
    /// # Errors
    /// Refuses a foreign challenge and every other publication.
    pub fn answer_probe(
        &self,
        challenge: CandidateChallenge,
        publication: LocatorGeneration,
        address: &OnionLocator,
    ) -> Result<CandidateResponse> {
        let view = self.journal.view()?;
        let committed = view
            .decided
            .iter()
            .rev()
            .find(|(_, decision)| is_commit(decision))
            .map(|(offer, _)| offer);
        for offer in view.snapshot.pending().into_iter().chain(committed) {
            let candidate = &offer.offer.candidate;
            if challenge.offer_digest != offer.offer.commitment()? {
                continue;
            }
            let expected = CandidateChallenge {
                challenge: challenge.challenge,
                ..challenge_for(self.journal.store.enrollment(), offer)?
            };
            if challenge != expected
                || challenge.challenge == [0; 32]
                || candidate.generation != publication.get()
                || candidate.locator != address.to_string()
            {
                return Err(RolloverError::Probe);
            }
            return Ok(CandidateResponse {
                challenge,
                publication_generation: publication.get(),
            });
        }
        Err(RolloverError::Probe)
    }

    fn sign(&self, transcript: &[u8]) -> Result<Vec<u8>> {
        let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
        let length = self
            .key
            .sign(transcript, &mut signature)
            .map_err(|_| RolloverError::Signature)?;
        if length != ML_DSA_87_SIGNATURE_BYTES {
            return Err(RolloverError::Signature);
        }
        Ok(signature)
    }
}

fn same_floor(before: PinCheckpoint, retained: PinCheckpoint) -> Result<()> {
    if before != retained {
        return Err(RolloverError::Checkpoint);
    }
    Ok(())
}

/// A fresh random challenge for one exact offer.
fn challenge_for(
    enrollment: &RolloverEnrollment,
    offer: &SignedOffer,
) -> Result<CandidateChallenge> {
    let mut challenge = [0; 32];
    aws_lc_rs::rand::fill(&mut challenge).map_err(|_| RolloverError::Probe)?;
    let offer = &offer.offer;
    Ok(CandidateChallenge {
        version: VERSION,
        scope: enrollment.scope().clone(),
        candidate: offer.candidate.clone(),
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        probe_nonce: offer.probe_nonce,
        staged_checkpoint: offer.staged_checkpoint(enrollment.root_digest)?,
        challenge,
    })
}

/// Peer side: the durable pins of one paired Hub.
pub struct HubAddressPins {
    journal: Arc<Journal>,
    turn: tokio::sync::Mutex<()>,
}

impl HubAddressPins {
    /// # Errors
    /// Refuses a foreign scope and a journal that differs from its
    /// independent floor.
    pub fn mount(
        path: &Path,
        enrollment: RolloverEnrollment,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<Self> {
        Ok(Self {
            journal: Arc::new(Journal::mount(path, enrollment, checkpoints, mode)?),
            turn: tokio::sync::Mutex::new(()),
        })
    }

    /// The address to dial, read from the durable journal each time.
    ///
    /// # Errors
    /// Fails while the journal is unreadable or unsettled, and while the last
    /// applied commit is one that the Hub already replaced.
    pub fn active_locator(&self) -> Result<OnionLocator> {
        let view = self.journal.view()?;
        let durable = self.journal.store.current()?;
        if durable.revision() != view.snapshot.revision() || durable.is_recovering() {
            return Err(RolloverError::Invalid);
        }
        if self.journal.store.superseded()? == Some(durable.active_record()) {
            return Err(RolloverError::Stale);
        }
        Ok(durable.active().locator().clone())
    }

    /// # Errors
    /// Fails while a write is unsettled.
    pub fn state(&self) -> Result<HubAddressReply> {
        Ok(reply(&self.journal.view()?.snapshot, None))
    }

    /// Settle an interrupted write on its original image.
    ///
    /// # Errors
    /// Stays closed while the durable image is neither the state before nor
    /// the state after that write.
    pub fn reconcile(&self) -> Result<()> {
        self.journal.reconcile()
    }

    /// Apply one step of the signed chain. `probe` must reach the given
    /// address through the authenticated Fleet transport of the paired Hub.
    /// An offer is stored even when its candidate cannot be reached yet, but
    /// only a reached candidate is reported as staged.
    ///
    /// # Errors
    /// `Expired` also covers a clock difference: nothing was written, and the
    /// same step may be delivered again.
    pub async fn receive<F, Fut>(
        &self,
        request: HubAddressRequest,
        probe: F,
    ) -> Result<HubAddressReply>
    where
        F: Fn(OnionLocator, CandidateChallenge) -> Fut,
        Fut: Future<Output = Result<CandidateResponse>>,
    {
        let _turn = self.turn.lock().await;
        request.validate()?;
        match request {
            HubAddressRequest::State => self.read(None).await,
            HubAddressRequest::Offer { offer } => self.offer(offer, probe).await,
            HubAddressRequest::Decision {
                offer,
                decision,
                superseded,
            } => self.decision(offer, decision, superseded, probe).await,
        }
    }

    async fn offer<F, Fut>(&self, offer: SignedOffer, probe: F) -> Result<HubAddressReply>
    where
        F: Fn(OnionLocator, CandidateChallenge) -> Fut,
        Fut: Future<Output = Result<CandidateResponse>>,
    {
        let signed = offer.clone();
        let revision = self
            .blocking(move |journal| {
                let mut view = journal.view()?;
                let now = now_ms()?;
                if !signed.offer.is_live(now) {
                    return Err(RolloverError::Expired);
                }
                if view
                    .snapshot
                    .pending()
                    .is_none_or(|known| known.offer != signed.offer)
                {
                    journal.apply(&mut view, |store, revision| {
                        store.stage_at(revision, signed, now)
                    })?;
                }
                Ok(view.snapshot.revision())
            })
            .await?;
        let root = self.journal.store.enrollment().root_digest;
        let staged = offer.offer.staged_checkpoint(root)?;
        let reached = self.reach(&offer, probe).await.is_ok();
        self.read(reached.then_some((revision, staged))).await
    }

    async fn decision<F, Fut>(
        &self,
        offer: SignedOffer,
        decision: SignedDecision,
        superseded: bool,
        probe: F,
    ) -> Result<HubAddressReply>
    where
        F: Fn(OnionLocator, CandidateChallenge) -> Fut,
        Fut: Future<Output = Result<CandidateResponse>>,
    {
        let step = (offer.clone(), decision.clone());
        let Some(revision) = self
            .blocking(move |journal| unapplied(journal, &step))
            .await?
        else {
            return self.read(None).await;
        };
        if is_commit(&decision) && !superseded {
            self.reach(&offer, probe).await?;
        }
        self.blocking(move |journal| {
            let mut view = journal.view()?;
            if view.snapshot.revision() != revision {
                return Err(RolloverError::Stale);
            }
            if superseded {
                journal
                    .store
                    .mark_superseded(decision.decision.commitment()?)
                    .map_err(|_| RolloverError::Storage)?;
            }
            let (now, retained) = (now_ms()?, view.retained);
            journal.apply(&mut view, |store, revision| {
                store.append_decided(revision, offer, decision, now, |before| {
                    same_floor(before, retained)
                })
            })
        })
        .await?;
        self.read(None).await
    }

    /// The challenge is answered only by the publication of this candidate.
    async fn reach<F, Fut>(&self, offer: &SignedOffer, probe: F) -> Result<()>
    where
        F: Fn(OnionLocator, CandidateChallenge) -> Fut,
        Fut: Future<Output = Result<CandidateResponse>>,
    {
        let expected = challenge_for(self.journal.store.enrollment(), offer)?;
        let candidate = locator(&offer.offer.candidate)?;
        let answer = probe(candidate.locator().clone(), expected.clone())
            .await
            .map_err(|_| RolloverError::Probe)?;
        let wire = serde_json::to_vec(&answer).map_err(|_| RolloverError::Probe)?;
        CandidateResponse::verify_wire(&wire, &expected).map_err(|_| RolloverError::Probe)?;
        if answer.publication_generation != offer.offer.candidate.generation {
            return Err(RolloverError::Probe);
        }
        Ok(())
    }

    /// Report the durable state. A reached candidate counts only while the
    /// journal is still the one that was probed for.
    async fn read(&self, staged: Option<(PinRevision, Digest)>) -> Result<HubAddressReply> {
        self.blocking(move |journal| {
            let view = journal.view()?;
            let staged = staged
                .filter(|(revision, _)| *revision == view.snapshot.revision())
                .map(|(_, checkpoint)| checkpoint);
            Ok(reply(&view.snapshot, staged))
        })
        .await
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Journal) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let journal = Arc::clone(&self.journal);
        tokio::task::spawn_blocking(move || work(&journal))
            .await
            .map_err(|_| RolloverError::OutcomeUncertain)?
    }
}

/// Check a decision before any probe. `None` means it is already applied.
fn unapplied(journal: &Journal, (offer, decision): &Step) -> Result<Option<PinRevision>> {
    let view = journal.view()?;
    if let Some((_, known)) = view
        .decided
        .iter()
        .find(|(_, known)| known.decision.offer_digest == decision.decision.offer_digest)
    {
        return if known.decision == decision.decision {
            Ok(None)
        } else {
            Err(RolloverError::Conflict)
        };
    }
    let enrollment = journal.store.enrollment();
    enrollment.verify_offer(offer)?;
    enrollment.verify_decision(offer, decision)?;
    if decision.decision.decided_at_ms > now_ms()? {
        return Err(RolloverError::Expired);
    }
    if offer.offer.prior_lineage != view.snapshot.lineage() {
        return Err(RolloverError::Stale);
    }
    if view
        .snapshot
        .pending()
        .is_some_and(|known| known.offer != offer.offer)
    {
        return Err(RolloverError::Conflict);
    }
    Ok(Some(view.snapshot.revision()))
}

fn reply(snapshot: &PinSnapshot, staged_checkpoint: Option<Digest>) -> HubAddressReply {
    HubAddressReply {
        lineage: snapshot.lineage(),
        active_generation: snapshot.active().generation().get(),
        high_water: snapshot.high_water().get(),
        staged_checkpoint,
    }
}
