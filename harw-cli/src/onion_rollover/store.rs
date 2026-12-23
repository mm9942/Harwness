use std::collections::HashSet;
use std::sync::Arc;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, unlink_at, write_atomic_at_with_outcome,
};
use harw_protocol::onion_rollover::{CommittedAck, HandoverProgress, HandoverState};
use harw_session_remote::rollover::archive::DecisionArchive;

use super::*;

const STATE: &str = "controller-v1.json";
const LOCK: &str = "controller.lock";
const WAL: &str = "controller-v1.pending";
const WITHDRAWN: &str = "controller-v1.withdrawn";
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_HISTORY: usize = harw_protocol::onion_rollover::MAX_RETAINED_DECISIONS;

/// One private writer across processes and restarts. A disk image is usable
/// only after its whole signed history and independently retained floor verify.
pub(crate) struct Journal {
    directory: PrivateDirectory,
    writer: File,
    signer: LocatorSigner,
    genesis: RouteVersion,
    genesis_high_water: u64,
    floor: Digest,
    uncertain: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u16,
    anchor: Digest,
    #[serde(default, skip_serializing_if = "DecisionArchive::is_empty")]
    archive: DecisionArchive,
    history: Vec<Completed>,
    pending: Option<SignedOffer>,
    staged: Option<StageReceipt>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Completed {
    offer: SignedOffer,
    decision: SignedDecision,
    stage: Option<StageReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmation: Option<CommittedAck>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StageReceipt {
    publication: u64,
    challenge: Digest,
    checkpoint: Digest,
    observed_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteAhead {
    anchor: Digest,
    before: Digest,
    after: Digest,
}

pub(crate) struct View {
    pub(crate) revision: Digest,
    pub(crate) active: RouteVersion,
    pub(crate) pending: Option<SignedOffer>,
    pub(crate) completed: Arc<[HandoverState]>,
    pub(crate) staged: bool,
    pub(super) stage_until_ms: Option<u64>,
    pub(crate) checkpoint: Digest,
    pub(super) active_record: Digest,
    lineage: Digest,
    high_water: u64,
    decision_epoch: u64,
}

impl View {
    pub(crate) fn next_generation(&self) -> Result<u64> {
        self.high_water
            .checked_add(1)
            .ok_or("rollover generation exhausted")
    }

    pub(crate) fn active_handover(&self) -> Option<&HandoverState> {
        self.completed.iter().rev().find(|state| {
            state.offer.offer.candidate == self.active
                && state.decision.as_ref().is_some_and(|decision| {
                    matches!(decision.decision.kind, DecisionKind::Commit { .. })
                })
        })
    }
}

impl Journal {
    pub(crate) fn genesis_locator(&self) -> Result<OnionLocator> {
        locator(&self.genesis)
    }

    #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
    pub(crate) fn genesis(&self) -> &RouteVersion {
        &self.genesis
    }

    pub(crate) fn open(
        path: &Path,
        signer: LocatorSigner,
        genesis: RouteVersion,
        floor: Digest,
        provision: bool,
    ) -> Result<Self> {
        if genesis.generation != LocatorGeneration::FIRST.get() {
            return Err("rollover genesis must be explicit generation one");
        }
        Self::open_recipient(path, signer, genesis, floor, provision)
    }

    /// Only separately and explicitly enrolled recipients may start at a
    /// later verified active generation. This does not rebase the primary.
    pub(super) fn open_recipient(
        path: &Path,
        signer: LocatorSigner,
        genesis: RouteVersion,
        floor: Digest,
        provision: bool,
    ) -> Result<Self> {
        let initial = genesis.generation;
        Self::open_recipient_at(path, signer, genesis, initial, floor, provision)
    }

    pub(super) fn open_recipient_at(
        path: &Path,
        signer: LocatorSigner,
        genesis: RouteVersion,
        genesis_high_water: u64,
        floor: Digest,
        provision: bool,
    ) -> Result<Self> {
        if genesis.generation == 0 || genesis_high_water < genesis.generation {
            return Err("invalid rollover enrollment generation or floor");
        }
        let directory = PrivateDirectory::open(path)?;
        // A second journal cannot sign concurrently with the same authority.
        // Read-only checks by enrollment and independent recipients remain possible.
        signer.require_custody()?;
        signer
            .custody
            .try_lock()
            .map_err(|_| "locator signing authority already in use")?;
        if directory.file(WITHDRAWN)?.is_some() {
            return Err("this controller was withdrawn and requires independent re-enrollment");
        }
        let writer = open_beneath(
            directory.dir.as_fd(),
            Path::new(LOCK),
            if provision {
                OpenMode {
                    read: true,
                    ..OpenMode::write_create_new(0o600)
                }
            } else {
                OpenMode::read_write()
            },
        )
        .map_err(|_| "rollover controller lease is unavailable")?;
        directory.require_file(&writer)?;
        writer
            .try_lock()
            .map_err(|_| "rollover controller already has an owner")?;
        let mut journal = Self {
            directory,
            writer,
            signer,
            genesis,
            genesis_high_water,
            floor,
            uncertain: false,
        };
        let anchor = journal.anchor()?;
        if provision {
            if journal.directory.file(STATE)?.is_some()
                || journal.directory.file(WAL)?.is_some()
                || floor != checkpoint(anchor, anchor, anchor, journal.genesis_high_water, None)
            {
                return Err("rollover controller journal was already provisioned");
            }
            journal
                .writer
                .sync_all()
                .map_err(|_| "rollover controller lease could not be persisted")?;
            let state = State {
                version: VERSION,
                anchor,
                archive: DecisionArchive::default(),
                history: Vec::new(),
                pending: None,
                staged: None,
            };
            journal.write(STATE, &encode(&state)?)?;
        }
        let (_, _, view) = journal.load()?;
        if journal.marker()?.is_none() {
            journal.floor = view.checkpoint;
        }
        Ok(journal)
    }

    pub(super) fn directory(&self) -> &PrivateDirectory {
        &self.directory
    }

    pub(super) fn authority_directory(&self) -> &PrivateDirectory {
        &self.signer.directory
    }

    pub(super) fn withdraw(&self) -> Result<()> {
        self.require_owner()?;
        self.write(WITHDRAWN, &encode(&(VERSION, self.anchor()?, now_ms()?))?)
    }

    pub(crate) fn current(&self) -> Result<View> {
        self.require_clean()?;
        self.load().map(|(_, _, view)| view)
    }

    pub(crate) fn retain_active_publication(
        &mut self,
        fence: &crate::onion_identity::publication_fence::ClientPublicationFence,
        view: &View,
    ) -> Result<()> {
        let anchor = self.anchor()?;
        let retained = fence.retain_active(view.active_record, |record| {
            record == anchor
                || view.completed.iter().any(|state| {
                    state.decision.as_ref().is_some_and(|decision| {
                        matches!(decision.decision.kind, DecisionKind::Commit { .. })
                            && decision.decision.commitment().ok() == Some(record)
                    })
                })
        });
        if retained.is_err() {
            self.uncertain = true;
        }
        retained
    }

    pub(crate) fn public_key(&self) -> &[u8] {
        self.signer.public_key()
    }

    pub(crate) fn scope(&self) -> &RouteScope {
        &self.signer.scope
    }

    /// Recover only the actual durable original image. Recovery neither
    /// repeats signing/publication nor grants the other candidate.
    pub(crate) fn reconcile(&mut self) -> Result<View> {
        let (_, bytes, view) = self.load()?;
        if let Some(marker) = self.marker()? {
            let actual = digest(&bytes);
            if marker.anchor != self.anchor()?
                || (actual != marker.before && actual != marker.after)
            {
                return Err("rollover journal outcome remains uncertain");
            }
            self.directory
                .file(STATE)?
                .ok_or("rollover controller journal disappeared")?
                .sync_all()
                .map_err(|_| "rollover journal outcome remains uncertain")?;
            self.directory
                .dir
                .sync_all()
                .map_err(|_| "rollover journal outcome remains uncertain")?;
            self.clear_marker()?;
        } else {
            self.directory
                .dir
                .sync_all()
                .map_err(|_| "rollover journal outcome remains uncertain")?;
        }
        self.floor = view.checkpoint;
        self.uncertain = false;
        Ok(view)
    }

    /// Signed reservation precedes every publishing effect. The candidate
    /// key and paths are independently pre-provisioned and never created here.
    pub(crate) fn reserve(
        &mut self,
        expected: Digest,
        primary: &OnionPublication,
        target: &OnionLocator,
        lifetime_ms: u64,
    ) -> Result<SignedOffer> {
        let start = now_ms()?;
        if !(1..=MAX_OFFER_LIFETIME_MS).contains(&lifetime_ms) {
            return Err("invalid rollover reservation lifetime");
        }
        let scope = self.signer.scope.clone();
        self.reserve_at(expected, target, start, lifetime_ms, |view| {
            if matches_publication(&scope, &view.active, primary) {
                Ok(())
            } else {
                Err("rollover predecessor publication changed")
            }
        })
    }

    fn reserve_at(
        &mut self,
        expected: Digest,
        target: &OnionLocator,
        start: u64,
        lifetime_ms: u64,
        require_primary: impl FnOnce(&View) -> Result<()>,
    ) -> Result<SignedOffer> {
        let (mut doc, bytes, view) = self.editable(expected)?;
        require_primary(&view)?;
        if doc.pending.is_some() || doc.history.len() >= MAX_HISTORY {
            return Err("rollover reservation already owned or retained history is full");
        }
        let generation = view
            .high_water
            .checked_add(1)
            .ok_or("rollover generation exhausted")?;
        let mut rotation_id = [0; 16];
        let mut probe_nonce = [0; 32];
        aws_lc_rs::rand::fill(&mut rotation_id).map_err(|_| "rollover randomness unavailable")?;
        aws_lc_rs::rand::fill(&mut probe_nonce).map_err(|_| "rollover randomness unavailable")?;
        let offer = self.signer.offer(RouteOffer {
            version: VERSION,
            scope: self.signer.scope.clone(),
            prior: view.active,
            prior_record: view.active_record,
            prior_lineage: view.lineage,
            prior_high_water: view.high_water,
            candidate: RouteVersion {
                generation,
                locator: target.to_string(),
            },
            rotation_id,
            probe_nonce,
            not_before_ms: start,
            expires_at_ms: start
                .checked_add(lifetime_ms)
                .ok_or("rollover lifetime exhausted")?,
        })?;
        doc.pending = Some(offer.clone());
        self.replace(&bytes, &doc, || {})?;
        Ok(offer)
    }

    #[cfg(test)]
    pub(super) fn fixture_abort_at(&mut self, target: &OnionLocator, start: u64) -> Result<()> {
        self.reserve_at(self.current()?.revision, target, start, 100, |_| Ok(()))?;
        self.finish(
            self.current()?.revision,
            start + 150,
            DecisionKind::Abort,
            None,
            || {},
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn backup_fixture_cutover(&mut self, target: &OnionLocator) -> Result<View> {
        let aborted = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443"
            .parse()
            .map_err(|_| "fixture locator")?;
        self.fixture_abort_at(&aborted, 100)?;
        let next = self.reserve_at(self.current()?.revision, target, 300, 100, |_| Ok(()))?;
        let stage = StageReceipt {
            publication: 1,
            challenge: [7; 32],
            checkpoint: next
                .offer
                .staged_checkpoint(self.anchor()?)
                .map_err(|_| "fixture checkpoint")?,
            observed_at_ms: 325,
        };
        let revision = self.retain_stage(self.current()?.revision, stage.clone(), || Ok(()))?;
        self.finish(
            revision,
            350,
            DecisionKind::Commit {
                drain_until_ms: 400,
            },
            Some(stage),
            || {},
        )?;
        self.current()
    }

    pub(crate) fn abort(&mut self, expected: Digest) -> Result<SignedDecision> {
        self.finish(expected, now_ms()?, DecisionKind::Abort, None, || {})
    }

    pub(crate) async fn record_staged(
        &mut self,
        expected: Digest,
        candidate: &OnionPublication,
        staging: &RolloverStageObservation,
    ) -> Result<Digest> {
        let (stage, offer) = self.stage_receipt(expected, candidate, staging).await?;
        let observed_at_ms = stage.observed_at_ms;
        self.retain_stage(expected, stage, || {
            require_live_client_stage(staging, candidate, &offer, observed_at_ms)
        })
    }

    #[cfg(feature = "onion-internal-probe")]
    pub(crate) fn resolve_internal_stage(
        &mut self,
        expected: Digest,
        candidate: &OnionPublication,
        request: &harw_node_listener::internal_probe::InternalStageRequest,
    ) -> Result<Digest> {
        let (doc, _, view) = self.editable(expected)?;
        let offer = view.pending.ok_or("rollover reservation is absent")?;
        if self.scope().plane != RolloverPlane::Internal
            || !matches_publication(self.scope(), &offer.offer.candidate, candidate)
        {
            return Err("rollover candidate publication changed");
        }
        let commitment = offer
            .offer
            .commitment()
            .map_err(|_| "invalid locator offer")?;
        let (challenge, checkpoint, observed_at_ms) = request
            .receipt(commitment, candidate)
            .ok_or("no current authenticated Agent candidate receipt")?;
        let Some(observed_at_ms) = observed_at_ms else {
            return if doc.staged.is_some_and(|receipt| {
                receipt.matches(candidate.generation(), challenge, checkpoint)
            }) {
                Ok(expected)
            } else {
                Err("the exact Agent candidate receipt was not retained")
            };
        };
        let now = now_ms()?;
        if now
            .checked_sub(observed_at_ms)
            .is_none_or(|age| age > STAGE_FRESHNESS_MS)
            || !offer.offer.is_live(now)
        {
            return Err("rollover staging proof is stale");
        }
        let stage = StageReceipt {
            publication: candidate.generation(),
            challenge,
            checkpoint,
            observed_at_ms,
        };
        stage.validate(&offer.offer, self.anchor()?)?;
        self.retain_stage(expected, stage, || {
            if request.receipt(commitment, candidate).is_none() {
                return Err("Agent candidate authority retired before the journal write");
            }
            Ok(())
        })
    }

    fn retain_stage(
        &mut self,
        expected: Digest,
        stage: StageReceipt,
        current: impl FnOnce() -> Result<()>,
    ) -> Result<Digest> {
        let (mut doc, bytes, view) = self.editable(expected)?;
        if let Some(recorded) = &doc.staged {
            return if *recorded == stage {
                Ok(view.revision)
            } else {
                Err("rollover stage receipt conflicts")
            };
        }
        doc.staged = Some(stage);
        self.replace_checked(&bytes, &doc, current)?;
        Ok(self.current()?.revision)
    }

    /// Revalidate the actual live staging evidence and enrolled participant
    /// before writing the immutable signed cutover. No public receipt payload
    /// can select a peer, publication, challenge or generation.
    pub(crate) async fn commit(
        &mut self,
        expected: Digest,
        primary: &OnionPublication,
        candidate: &OnionPublication,
        staging: &RolloverStageObservation,
        drain_ms: u64,
        fence: impl FnOnce() -> Result<()>,
    ) -> Result<SignedDecision> {
        let view = self.current()?;
        if !matches_publication(self.scope(), &view.active, primary) {
            return Err("rollover predecessor publication changed");
        }
        let (stage, offer) = self.stage_receipt(expected, candidate, staging).await?;
        let observed_at_ms = stage.observed_at_ms;
        let now = now_ms()?;
        if !matches_publication(self.scope(), &view.active, primary) {
            return Err("rollover predecessor publication changed");
        }
        let drain_until_ms = now
            .checked_add(drain_ms)
            .ok_or("rollover drain deadline exhausted")?;
        self.finish_checked(
            expected,
            now,
            DecisionKind::Commit { drain_until_ms },
            Some(stage),
            || {
                if !primary.is_live() {
                    return Err("rollover predecessor publication retired before commit");
                }
                require_live_client_stage(staging, candidate, &offer, observed_at_ms)?;
                fence()
            },
        )
    }

    /// Prepare one private member of a single, all-required decision group.
    /// Only the primary's durable commit may release any prepared decisions.
    pub(super) async fn prepare_group_commit(
        &self,
        expected: Digest,
        primary: &OnionPublication,
        candidate: &OnionPublication,
        staging: &RolloverStageObservation,
        decided_at_ms: u64,
        drain_until_ms: u64,
    ) -> Result<SignedDecision> {
        let (stage, pending) = self.stage_receipt(expected, candidate, staging).await?;
        let (doc, _, view) = self.editable(expected)?;
        let offer = doc.pending.ok_or("group reservation absent")?;
        if !matches_publication(self.scope(), &view.active, primary)
            || offer.offer != pending
            || doc.staged.as_ref() != Some(&stage)
            || !pending.is_live(decided_at_ms)
            || decided_at_ms > now_ms()?
            || decided_at_ms < stage.observed_at_ms
            || drain_until_ms
                .checked_sub(decided_at_ms)
                .is_none_or(|ms| ms > MAX_OFFER_LIFETIME_MS)
        {
            return Err("group commit lacks a current stage or matching deadline");
        }
        require_live_client_stage(staging, candidate, &pending, stage.observed_at_ms)?;
        self.sign_decision(
            &offer,
            &view,
            decided_at_ms,
            DecisionKind::Commit { drain_until_ms },
        )
    }

    pub(super) fn finalize_group_commit(
        &mut self,
        expected: Digest,
        decision: &SignedDecision,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let (mut doc, bytes, _) = self.editable(expected)?;
        let offer = doc.pending.take().ok_or("group reservation absent")?;
        let stage = doc.staged.take().ok_or("group stage absent")?;
        if !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
            return Err("group commit requires a signed commit decision");
        }
        doc.history.push(Completed {
            offer,
            decision: decision.clone(),
            stage: Some(stage),
            confirmation: None,
        });
        // Full replay verifies scope, signer, lineage, generation, stage
        // receipt and epoch before the write-ahead record can be installed.
        self.replace_checked(&bytes, &doc, check)
    }

    #[cfg(feature = "onion-internal-probe")]
    pub(crate) fn commit_internal(
        &mut self,
        expected: Digest,
        primary: &OnionPublication,
        candidate: &OnionPublication,
        request: &harw_node_listener::internal_probe::InternalStageObservation,
        drain_ms: u64,
        fence: impl FnOnce(),
    ) -> Result<SignedDecision> {
        let (doc, _, view) = self.editable(expected)?;
        let offer = view.pending.ok_or("Agent rollover reservation is absent")?;
        if self.scope().plane != RolloverPlane::Internal
            || !matches_publication(self.scope(), &view.active, primary)
            || !matches_publication(self.scope(), &offer.offer.candidate, candidate)
        {
            return Err("Agent rollover publication changed before commit");
        }
        let commitment = offer
            .offer
            .commitment()
            .map_err(|_| "invalid Agent locator offer")?;
        let Some((challenge, checkpoint, Some(observed_at_ms))) =
            request.receipt(commitment, candidate)
        else {
            return Err("Agent rollover needs a live authenticated stage submission");
        };
        let stage = StageReceipt {
            publication: candidate.generation(),
            challenge,
            checkpoint,
            observed_at_ms,
        };
        if doc.staged.as_ref() != Some(&stage) {
            return Err("Agent rollover lacks the original durable stage receipt");
        }
        let now = now_ms()?;
        if now
            .checked_sub(observed_at_ms)
            .is_none_or(|age| age > STAGE_FRESHNESS_MS)
            || !offer.offer.is_live(now)
        {
            return Err("Agent rollover stage receipt is stale");
        }
        let drain_until_ms = now
            .checked_add(drain_ms)
            .ok_or("Agent drain deadline exhausted")?;
        self.finish_checked(
            expected,
            now,
            DecisionKind::Commit { drain_until_ms },
            Some(stage),
            || {
                if !primary.is_live() || request.receipt(commitment, candidate).is_none() {
                    return Err("Agent rollover authority retired before commit");
                }
                fence();
                Ok(())
            },
        )
    }

    async fn stage_receipt(
        &self,
        expected: Digest,
        candidate: &OnionPublication,
        staging: &RolloverStageObservation,
    ) -> Result<(StageReceipt, RouteOffer)> {
        let view = self.current()?;
        let offer = view.pending.ok_or("rollover reservation is absent")?;
        if view.revision != expected
            || !matches_publication(self.scope(), &offer.offer.candidate, candidate)
        {
            return Err("rollover publication or expected revision changed");
        }
        let commitment = offer
            .offer
            .commitment()
            .map_err(|_| "invalid locator offer")?;
        let (challenge, checkpoint, observed_at_ms) = staging
            .receipt(commitment, candidate)
            .await
            .ok_or("no current authenticated candidate receipt")?;
        require_live_client_stage(staging, candidate, &offer.offer, observed_at_ms)?;
        let stage = StageReceipt {
            publication: candidate.generation(),
            challenge,
            checkpoint,
            observed_at_ms,
        };
        stage.validate(&offer.offer, self.anchor()?)?;
        Ok((stage, offer.offer))
    }

    fn finish(
        &mut self,
        expected: Digest,
        now: u64,
        kind: DecisionKind,
        stage: Option<StageReceipt>,
        fence: impl FnOnce(),
    ) -> Result<SignedDecision> {
        self.finish_checked(expected, now, kind, stage, || {
            fence();
            Ok(())
        })
    }

    fn finish_checked(
        &mut self,
        expected: Digest,
        now: u64,
        kind: DecisionKind,
        stage: Option<StageReceipt>,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<SignedDecision> {
        let (mut doc, bytes, view) = self.editable(expected)?;
        let offer = doc.pending.take().ok_or("rollover reservation is absent")?;
        let recorded = doc.staged.take();
        if matches!(kind, DecisionKind::Commit { .. }) && (stage.is_none() || recorded != stage) {
            return Err("rollover commit lacks the original durable stage receipt");
        }
        let decision = self.sign_decision(&offer, &view, now, kind)?;
        doc.history.push(Completed {
            offer,
            decision: decision.clone(),
            stage: recorded,
            confirmation: None,
        });
        self.replace_checked(&bytes, &doc, check)?;
        Ok(decision)
    }

    fn sign_decision(
        &self,
        offer: &SignedOffer,
        view: &View,
        now: u64,
        kind: DecisionKind,
    ) -> Result<SignedDecision> {
        self.signer.decision(
            offer,
            RouteDecision {
                version: VERSION,
                offer_digest: offer
                    .offer
                    .commitment()
                    .map_err(|_| "invalid locator offer")?,
                rotation_id: offer.offer.rotation_id,
                candidate_generation: offer.offer.candidate.generation,
                decided_at_ms: now,
                decision_epoch: view
                    .decision_epoch
                    .checked_add(1)
                    .ok_or("rollover decision epoch exhausted")?,
                kind,
            },
        )
    }

    pub(crate) fn read_confirmation(&self, id: Digest) -> Result<Option<CommittedAck>> {
        self.require_clean()?;
        let (doc, _, _) = self.load()?;
        Ok(doc
            .history
            .into_iter()
            .filter_map(|row| row.confirmation)
            .find(|ack| ack.commitment().ok() == Some(id)))
    }

    #[cfg(test)]
    pub(super) fn confirm_committed(&mut self, ack: &CommittedAck) -> Result<CommittedAck> {
        self.confirm_committed_checked(ack, || Ok(()))
    }

    pub(crate) async fn confirm_client_committed(
        &mut self,
        request: &harw_node_listener::rollover::AuthenticatedCommitAck,
    ) -> Result<CommittedAck> {
        let ack = request
            .verify()
            .await
            .ok_or("Client confirmation authority retired")?;
        self.confirm_committed_checked(ack, || {
            request
                .is_live()
                .then_some(())
                .ok_or("Client confirmation authority retired")
        })
    }

    #[cfg(feature = "onion-internal-probe")]
    pub(crate) fn confirm_internal_committed(
        &mut self,
        request: &harw_node_listener::internal_probe::InternalCommitRequest,
    ) -> Result<CommittedAck> {
        if request.is_lookup() {
            return Err("Agent confirmation lookup cannot write a receipt");
        }
        let ack = request
            .acknowledgement()
            .ok_or("Agent confirmation authority retired")?;
        if ack.scope.plane != RolloverPlane::Internal {
            return Err("Agent confirmation is outside the Internal plane");
        }
        self.confirm_committed_checked(ack, || {
            request
                .acknowledgement()
                .map(|_| ())
                .ok_or("Agent confirmation authority retired")
        })
    }

    fn confirm_committed_checked(
        &mut self,
        ack: &CommittedAck,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<CommittedAck> {
        self.require_clean()?;
        let (mut doc, bytes, view) = self.load()?;
        if view.active != ack.candidate || ack.scope != self.signer.scope {
            return Err("rollover confirmation is not for the active scoped candidate");
        }
        let anchor = self.anchor()?;
        let row = doc
            .history
            .iter_mut()
            .rev()
            .find(|row| {
                matches!(row.decision.decision.kind, DecisionKind::Commit { .. })
                    && row.offer.offer.candidate == ack.candidate
            })
            .ok_or("rollover confirmation is missing its original commit")?;
        let exact = CommittedAck::from_transition(&row.offer.offer, &row.decision.decision, anchor)
            .map_err(|_| "rollover confirmation is invalid")?;
        if exact != *ack {
            return Err("rollover confirmation differs from the original commit");
        }
        if let Some(recorded) = &row.confirmation {
            return if *recorded == exact {
                Ok(recorded.clone())
            } else {
                Err("rollover confirmation conflicts")
            };
        }
        row.confirmation = Some(exact.clone());
        self.replace_checked(&bytes, &doc, check)?;
        Ok(exact)
    }

    fn editable(&self, expected: Digest) -> Result<(State, Vec<u8>, View)> {
        self.require_clean()?;
        let current = self.load()?;
        if current.2.revision != expected {
            return Err("rollover compare-and-swap is stale");
        }
        Ok(current)
    }

    fn require_clean(&self) -> Result<()> {
        self.require_owner()?;
        if self.directory.file(WITHDRAWN)?.is_some() {
            return Err("rollover controller was withdrawn");
        }
        if self.uncertain || self.marker()?.is_some() {
            return Err("rollover journal outcome remains uncertain");
        }
        Ok(())
    }

    fn require_owner(&self) -> Result<()> {
        self.signer.require_custody()?;
        self.directory.still_owned()?;
        if !self.directory.same_file(LOCK, &self.writer)? {
            return Err("rollover controller lease was replaced");
        }
        Ok(())
    }

    fn load(&self) -> Result<(State, Vec<u8>, View)> {
        self.require_owner()?;
        let file = self
            .directory
            .file(STATE)?
            .ok_or("rollover journal is absent")?;
        let bytes = read_bounded(file, MAX_BYTES)?;
        let mut doc =
            serde_json::from_slice::<State>(&bytes).map_err(|_| "rollover journal is invalid")?;
        if encode(&doc)? != bytes || doc.anchor != self.anchor()? {
            return Err("rollover journal is noncanonical");
        }
        std::mem::take(&mut doc.archive)
            .restore(&self.directory.dir, doc.anchor, &mut doc.history)
            .map_err(|_| "signed decision archive is unavailable or inconsistent")?;
        let view = self.verify(&doc, digest(&bytes))?;
        Ok((doc, bytes, view))
    }

    fn verify(&self, doc: &State, revision: Digest) -> Result<View> {
        let anchor = self.anchor()?;
        if doc.version != VERSION || doc.anchor != anchor || doc.history.len() > MAX_HISTORY {
            return Err("rollover journal anchor or bounds changed");
        }
        let mut replay = Replay {
            active: self.genesis.clone(),
            active_record: anchor,
            lineage: anchor,
            high_water: self.genesis_high_water,
            decision_epoch: 0,
            pending: None,
            reservation_ids: HashSet::new(),
            host_keys: HashSet::from([locator(&self.genesis)?.host().to_owned()]),
        };
        let mut retained = replay.checkpoint(anchor) == self.floor;
        for transition in &doc.history {
            replay.reserve(&self.signer, &transition.offer)?;
            retained |= replay.checkpoint(anchor) == self.floor;
            replay.finish(&self.signer, transition, anchor)?;
            retained |= replay.checkpoint(anchor) == self.floor;
        }
        if let Some(offer) = &doc.pending {
            replay.reserve(&self.signer, offer)?;
            if let Some(stage) = &doc.staged {
                stage.validate(&offer.offer, anchor)?;
            }
            retained |= replay.checkpoint(anchor) == self.floor;
        } else if doc.staged.is_some() {
            return Err("rollover journal retained a receipt without its offer");
        }
        if !retained {
            return Err("rollover controller journal predates independent checkpoint");
        }
        Ok(View {
            revision,
            checkpoint: replay.checkpoint(anchor),
            active: replay.active,
            active_record: replay.active_record,
            lineage: replay.lineage,
            high_water: replay.high_water,
            decision_epoch: replay.decision_epoch,
            pending: doc.pending.clone(),
            completed: doc
                .history
                .iter()
                .map(|row| HandoverState {
                    offer: row.offer.clone(),
                    decision: Some(row.decision.clone()),
                    progress: HandoverProgress {
                        required: 1,
                        staged: u16::from(row.stage.is_some()),
                        committed: u16::from(row.confirmation.is_some()),
                    },
                })
                .collect::<Vec<_>>()
                .into(),
            staged: doc.staged.is_some(),
            stage_until_ms: doc
                .staged
                .as_ref()
                .map(|stage| stage.observed_at_ms.saturating_add(STAGE_FRESHNESS_MS)),
        })
    }

    pub(super) fn anchor(&self) -> Result<Digest> {
        locator(&self.genesis)?;
        self.genesis
            .anchor_at_floor(
                &self.signer.scope,
                digest(self.signer.public_key()),
                self.genesis_high_water,
            )
            .map_err(|_| "invalid rollover genesis")
    }

    fn replace(&mut self, before: &[u8], doc: &State, fence: impl FnOnce()) -> Result<()> {
        self.replace_checked(before, doc, || {
            fence();
            Ok(())
        })
    }

    fn replace_checked(
        &mut self,
        before: &[u8],
        doc: &State,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let view = self.verify(doc, [0; 32])?;
        let mut compact = doc.clone();
        compact.archive =
            DecisionArchive::seal(&self.directory.dir, doc.anchor, &mut compact.history)
                .map_err(|_| "signed decision archive could not be retained")?;
        let after = encode(&compact)?;
        let marker = WriteAhead {
            anchor: doc.anchor,
            before: digest(before),
            after: digest(&after),
        };
        self.require_owner()?;
        check()?;
        self.uncertain = true;
        self.write(WAL, &encode(&marker)?)?;
        self.write(STATE, &after)?;
        self.clear_marker()?;
        self.floor = view.checkpoint;
        self.uncertain = false;
        Ok(())
    }

    fn marker(&self) -> Result<Option<WriteAhead>> {
        self.directory
            .file(WAL)?
            .map(|file| {
                let bytes = read_bounded(file, 512)?;
                serde_json::from_slice(&bytes)
                    .map_err(|_| "rollover journal outcome remains uncertain")
            })
            .transpose()
    }

    fn write(&self, name: &str, data: &[u8]) -> Result<()> {
        match write_atomic_at_with_outcome(
            self.directory.dir.as_fd(),
            OsStr::new(name),
            data,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            Ok(AtomicWriteOutcome::DurabilityUncertain(_)) | Err(_) => {
                Err("rollover journal outcome remains uncertain")
            }
        }
    }

    fn clear_marker(&self) -> Result<()> {
        unlink_at(self.directory.dir.as_fd(), Path::new(WAL))
            .map_err(|_| "rollover journal outcome remains uncertain")?;
        self.directory
            .dir
            .sync_all()
            .map_err(|_| "rollover journal outcome remains uncertain")
    }
}

fn require_live_client_stage(
    staging: &RolloverStageObservation,
    candidate: &OnionPublication,
    offer: &RouteOffer,
    observed_at_ms: u64,
) -> Result<()> {
    let now = now_ms()?;
    if !staging.is_live(candidate)
        || !offer.is_live(now)
        || now
            .checked_sub(observed_at_ms)
            .is_none_or(|age| age > STAGE_FRESHNESS_MS)
    {
        return Err("rollover staging proof is stale");
    }
    Ok(())
}

struct Replay {
    active: RouteVersion,
    active_record: Digest,
    lineage: Digest,
    high_water: u64,
    decision_epoch: u64,
    pending: Option<Digest>,
    reservation_ids: HashSet<[u8; 16]>,
    host_keys: HashSet<String>,
}

impl Replay {
    fn reserve(&mut self, signer: &LocatorSigner, signed: &SignedOffer) -> Result<()> {
        signer.verify_offer(signed)?;
        let offer = &signed.offer;
        let target = locator(&offer.candidate)?;
        if self.pending.is_some()
            || offer.prior != self.active
            || offer.prior_record != self.active_record
            || offer.prior_lineage != self.lineage
            || offer.prior_high_water != self.high_water
            || self.high_water.checked_add(1) != Some(offer.candidate.generation)
            || !self.reservation_ids.insert(offer.rotation_id)
            || !self.host_keys.insert(target.host().into())
        {
            return Err("rollover reservation is stale, conflicting or reused");
        }
        self.high_water = offer.candidate.generation;
        self.pending = Some(offer.commitment().map_err(|_| "invalid locator offer")?);
        Ok(())
    }

    fn finish(&mut self, signer: &LocatorSigner, row: &Completed, anchor: Digest) -> Result<()> {
        let offer = &row.offer.offer;
        let decision = &row.decision.decision;
        signer.verify(
            &decision
                .transcript()
                .map_err(|_| "invalid locator decision")?,
            &row.decision.signature,
        )?;
        if self.pending != Some(decision.offer_digest)
            || decision.rotation_id != offer.rotation_id
            || decision.candidate_generation != offer.candidate.generation
            || self.decision_epoch.checked_add(1) != Some(decision.decision_epoch)
            || decision.decided_at_ms < offer.not_before_ms
        {
            return Err("rollover decision violates signed lineage");
        }
        self.lineage = decision
            .commitment()
            .map_err(|_| "invalid locator decision")?;
        if let Some(stage) = &row.stage {
            stage.validate(offer, anchor)?;
        }
        if let Some(ack) = &row.confirmation {
            let exact = CommittedAck::from_transition(offer, decision, anchor)
                .map_err(|_| "invalid rollover commit confirmation")?;
            if exact != *ack {
                return Err("rollover confirmation differs from its signed decision");
            }
        }
        match (&decision.kind, &row.stage) {
            (DecisionKind::Abort, _) => {}
            (DecisionKind::Commit { .. }, Some(stage))
                if offer.is_live(decision.decided_at_ms)
                    && decision
                        .decided_at_ms
                        .checked_sub(stage.observed_at_ms)
                        .is_some_and(|age| age <= STAGE_FRESHNESS_MS) =>
            {
                self.active = offer.candidate.clone();
                self.active_record = self.lineage;
            }
            _ => return Err("rollover decision is missing its exact staging evidence"),
        }
        self.pending = None;
        self.decision_epoch = decision.decision_epoch;
        Ok(())
    }

    fn checkpoint(&self, anchor: Digest) -> Digest {
        checkpoint(
            anchor,
            self.active_record,
            self.lineage,
            self.high_water,
            self.pending,
        )
    }
}

impl StageReceipt {
    fn matches(&self, publication: u64, challenge: Digest, checkpoint: Digest) -> bool {
        self.publication == publication
            && self.challenge == challenge
            && self.checkpoint == checkpoint
    }

    fn validate(&self, offer: &RouteOffer, anchor: Digest) -> Result<()> {
        if self.publication == 0
            || self.challenge == [0; 32]
            || !offer.is_live(self.observed_at_ms)
            || self.checkpoint
                != offer
                    .staged_checkpoint(anchor)
                    .map_err(|_| "invalid staged pin checkpoint")?
        {
            return Err("rollover stage receipt does not match the reserved candidate");
        }
        Ok(())
    }
}

pub(super) fn checkpoint(
    anchor: Digest,
    record: Digest,
    lineage: Digest,
    high_water: u64,
    pending: Option<Digest>,
) -> Digest {
    let mut bytes = b"harw:onion-rollover:controller-checkpoint:v1\0".to_vec();
    bytes.extend(anchor);
    bytes.extend(record);
    bytes.extend(lineage);
    bytes.extend(high_water.to_be_bytes());
    bytes.extend(pending.unwrap_or([0; 32]));
    digest(&bytes)
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(|_| "could not encode rollover journal")?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("rollover journal reached its retained history limit");
    }
    Ok(bytes)
}

/// Whether `generation` was staged and confirmed in the journal below
/// `directory`. The running controller owns the lease of this journal, so the
/// image is read without it and no signature is verified. It is only good for
/// the local status and decides nothing.
#[cfg(feature = "onion-internal-probe")]
pub(super) fn recorded_progress(
    directory: &PrivateDirectory,
    generation: u64,
) -> Result<(bool, bool)> {
    directory.still_owned()?;
    let file = directory.file(STATE)?.ok_or("rollover journal is absent")?;
    let bytes = read_bounded(file, MAX_BYTES)?;
    let mut doc =
        serde_json::from_slice::<State>(&bytes).map_err(|_| "rollover journal is invalid")?;
    std::mem::take(&mut doc.archive)
        .restore(&directory.dir, doc.anchor, &mut doc.history)
        .map_err(|_| "signed decision archive is unavailable or inconsistent")?;
    let commit = doc.history.iter().find(|row| {
        row.offer.offer.candidate.generation == generation
            && matches!(row.decision.decision.kind, DecisionKind::Commit { .. })
    });
    if let Some(row) = commit {
        return Ok((row.stage.is_some(), row.confirmation.is_some()));
    }
    let staged = doc.staged.is_some()
        && doc
            .pending
            .is_some_and(|offer| offer.offer.candidate.generation == generation);
    Ok((staged, false))
}

fn read_bounded(file: File, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read rollover journal")?;
    if bytes.len() as u64 > max {
        return Err("rollover journal is oversized");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
    const CURRENT: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const CANDIDATE: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const NEXT: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";

    struct Fixture {
        directory: tempfile::TempDir,
        scope: RouteScope,
        public: Vec<u8>,
        genesis: RouteVersion,
        anchor: Digest,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let directory = tempfile::tempdir()?;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
            let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
            let public = key.public_key().as_ref().to_vec();
            let private = key.to_pkcs8v1()?;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(directory.path().join(KEY_FILE))?
                .write_all(private.as_ref())?;
            let scope = RouteScope {
                deployment: "test-deployment".into(),
                service: CLIENT_ONION_SERVICE.into(),
                plane: RolloverPlane::Client,
                node: "host".into(),
                transport_fingerprint: [1; 32],
                tenant: "tenant".into(),
                recipient_node: "recipient".into(),
                recipient_fingerprint: [2; 32],
                enrollment_revision: 10,
                policy_revision: 11,
                authority_id: "locator-authority".into(),
                authority_version: 2,
            };
            let genesis = RouteVersion {
                generation: 1,
                locator: CURRENT.into(),
            };
            let anchor = genesis.anchor(&scope, digest(&public))?;
            Ok(Self {
                directory,
                scope,
                public,
                genesis,
                anchor,
            })
        }

        fn open(&self, checkpoint: Digest, provision: bool) -> Result<Journal> {
            let signer = LocatorSigner::open(
                self.directory.path(),
                self.scope.clone(),
                self.public.clone(),
            )?;
            Journal::open(
                self.directory.path(),
                signer,
                self.genesis.clone(),
                checkpoint,
                provision,
            )
        }

        fn root_checkpoint(&self) -> Digest {
            checkpoint(self.anchor, self.anchor, self.anchor, 1, None)
        }
    }

    #[test]
    fn archived_signed_decisions_preserve_aborts_receipts_and_floor_after_32() -> TestResult {
        use super::super::recovery_export::RecoveryExport;
        use harw_session_remote::rollover::{MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle};

        let fixture = Fixture::new()?;
        let mut writer = fixture.open(fixture.root_checkpoint(), true)?;
        let mut expected = Vec::new();
        let mut first_ack = None;
        for generation in 2u8..=36 {
            // Distinct deterministic v3 test locators, no publisher or dial.
            let mut address = vec![generation; 32];
            let material = [b".onion checksum".as_slice(), address.as_slice(), &[3]].concat();
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA3_256, &material);
            address.extend_from_slice(&hash.as_ref()[..2]);
            address.push(3);
            let host = data_encoding::BASE32_NOPAD
                .encode(&address)
                .to_ascii_lowercase();
            let target = OnionLocator::new(&format!("{host}.onion"), 443)?;
            let now = u64::from(generation) * 1000;
            let offer =
                writer.reserve_at(writer.current()?.revision, &target, now, 200, |_| Ok(()))?;
            let revision = writer.current()?.revision;
            let decision = if matches!(generation, 2 | 22 | 34) {
                let receipt = StageReceipt {
                    publication: u64::from(generation),
                    challenge: [generation; 32],
                    checkpoint: offer.offer.staged_checkpoint(fixture.anchor)?,
                    observed_at_ms: now + 5,
                };
                let revision = writer.retain_stage(revision, receipt.clone(), || Ok(()))?;
                let decision = writer.finish(
                    revision,
                    now + 10,
                    DecisionKind::Commit {
                        drain_until_ms: now + 20,
                    },
                    Some(receipt),
                    || {},
                )?;
                let ack = CommittedAck::from_transition(
                    &offer.offer,
                    &decision.decision,
                    fixture.anchor,
                )?;
                writer.confirm_committed(&ack)?;
                first_ack.get_or_insert(ack);
                decision
            } else {
                writer.finish(revision, now + 220, DecisionKind::Abort, None, || {})?
            };
            expected.push((offer, decision));
        }
        let retained = writer.current()?.checkpoint;
        drop(writer);
        let writer = fixture.open(retained, false)?;
        let current = writer.current()?;
        assert_eq!(current.high_water, 36);
        assert_eq!(current.active.generation, 34);
        assert_eq!(current.completed.len(), 35);
        let first = first_ack.ok_or("missing first confirmation")?;
        assert!(writer.read_confirmation(first.commitment()?)? == Some(first));
        let directory = fixture.directory.path();
        let hot: State = serde_json::from_slice(&std::fs::read(directory.join(STATE))?)?;
        assert!(!hot.archive.is_empty() && hot.history.len() < 16);
        let exchange = tempfile::tempdir()?;
        std::fs::set_permissions(exchange.path(), std::fs::Permissions::from_mode(0o700))?;
        RecoveryExport::open(exchange.path(), &fixture.scope)?.publish(&current)?;
        let name = format!(
            "client-recovery-{}.json",
            blake3::Hash::from_bytes(fixture.scope.commitment()?)
        );
        let bytes = std::fs::read(exchange.path().join(name))?;
        assert!(bytes.len() <= MAX_RECOVERY_BUNDLE_BYTES);
        assert!(RecoveryBundle::from_json(&bytes)?.transitions() == expected);
        drop(writer);
        let page = std::fs::read_dir(directory)?
            .filter_map(std::result::Result::ok)
            .find(|f| {
                f.file_name()
                    .to_string_lossy()
                    .starts_with("signed-history-v1-")
            })
            .ok_or("missing signed page")?;
        std::fs::write(page.path(), b"{}")?;
        assert!(fixture.open(retained, false).is_err());
        Ok(())
    }

    #[test]
    fn committed_confirmation_is_idempotent_and_requires_live_authority_for_write() -> TestResult {
        let fixture = Fixture::new()?;
        let mut writer = fixture.open(fixture.root_checkpoint(), true)?;
        let view = writer.current()?;
        let offer = writer.reserve_at(view.revision, &CANDIDATE.parse()?, 100, 100, |_| Ok(()))?;
        let stage = StageReceipt {
            publication: 1,
            challenge: [7; 32],
            checkpoint: offer.offer.staged_checkpoint(fixture.anchor)?,
            observed_at_ms: 125,
        };
        let revision = writer.retain_stage(writer.current()?.revision, stage.clone(), || Ok(()))?;
        let decision = writer.finish(
            revision,
            150,
            DecisionKind::Commit {
                drain_until_ms: 210,
            },
            Some(stage),
            || {},
        )?;
        let ack = CommittedAck::from_transition(&offer.offer, &decision.decision, fixture.anchor)?;
        let before = writer.current()?.revision;
        let wrong = CommittedAck {
            checkpoint: [9; 32],
            ..ack.clone()
        };
        assert!(writer.confirm_committed(&wrong).is_err());
        assert!(
            writer
                .confirm_committed_checked(&ack, || Err("authority retired"))
                .is_err()
        );
        assert!(writer.marker()?.is_none());
        assert!(writer.read_confirmation(ack.commitment()?)?.is_none());
        assert_eq!(writer.current()?.revision, before);
        assert!(writer.confirm_committed(&ack)? == ack);
        let confirmed = writer.current()?;
        assert_ne!(before, confirmed.revision);
        assert!(writer.confirm_committed(&ack)? == ack);
        assert_eq!(writer.current()?.revision, confirmed.revision);
        drop(writer);
        let writer = fixture.open(confirmed.checkpoint, false)?;
        assert!(writer.read_confirmation(ack.commitment()?)? == Some(ack));
        assert_eq!(writer.current()?.revision, confirmed.revision);
        Ok(())
    }

    #[cfg(feature = "onion-internal-probe")]
    #[test]
    fn recorded_progress_belongs_to_exactly_one_generation() -> TestResult {
        let fixture = Fixture::new()?;
        let mut writer = fixture.open(fixture.root_checkpoint(), true)?;
        let directory = PrivateDirectory::open(fixture.directory.path())?;
        let progress = |generation| recorded_progress(&directory, generation);
        assert_eq!(progress(2)?, (false, false));
        let offer = writer.reserve_at(
            writer.current()?.revision,
            &CANDIDATE.parse()?,
            100,
            100,
            |_| Ok(()),
        )?;
        assert_eq!(progress(2)?, (false, false));
        let stage = StageReceipt {
            publication: 1,
            challenge: [7; 32],
            checkpoint: offer.offer.staged_checkpoint(fixture.anchor)?,
            observed_at_ms: 125,
        };
        let revision = writer.retain_stage(writer.current()?.revision, stage.clone(), || Ok(()))?;
        assert_eq!(progress(2)?, (true, false));
        assert_eq!(progress(3)?, (false, false));
        let decision = writer.finish(
            revision,
            150,
            DecisionKind::Commit {
                drain_until_ms: 210,
            },
            Some(stage),
            || {},
        )?;
        assert_eq!(progress(2)?, (true, false));
        let ack = CommittedAck::from_transition(&offer.offer, &decision.decision, fixture.anchor)?;
        writer.confirm_committed(&ack)?;
        assert_eq!(progress(2)?, (true, true));
        for other in [1, 3] {
            assert_eq!(progress(other)?, (false, false));
        }
        // An unreadable image is an error, never an unstaged recipient.
        std::fs::write(fixture.directory.path().join(STATE), b"{}")?;
        assert!(progress(2).is_err());
        Ok(())
    }

    #[test]
    fn stage_receipt_is_idempotent_and_survives_abort_and_reopen() -> TestResult {
        let fixture = Fixture::new()?;
        let mut writer = fixture.open(fixture.root_checkpoint(), true)?;
        let view = writer.current()?;
        let offer = writer.reserve_at(view.revision, &CANDIDATE.parse()?, 100, 100, |_| Ok(()))?;
        let staged = writer.current()?;
        let receipt = StageReceipt {
            publication: 1,
            challenge: [7; 32],
            checkpoint: offer.offer.staged_checkpoint(fixture.anchor)?,
            observed_at_ms: 150,
        };
        assert!(
            writer
                .retain_stage(staged.revision, receipt.clone(), || Err("withdrawn"))
                .is_err()
        );
        assert!(writer.marker()?.is_none());
        assert_eq!(writer.current()?.revision, staged.revision);
        assert!(!writer.current()?.staged);
        let revision = writer.retain_stage(staged.revision, receipt.clone(), || Ok(()))?;
        assert_ne!(revision, staged.revision);
        assert_eq!(
            writer.retain_stage(revision, receipt.clone(), || Ok(()))?,
            revision
        );
        let (doc, _, _) = writer.editable(revision)?;
        let retained = doc.staged.ok_or("missing receipt after staging")?;
        assert!(retained.matches(receipt.publication, receipt.challenge, receipt.checkpoint));
        assert!(!retained.matches(
            receipt.publication + 1,
            receipt.challenge,
            receipt.checkpoint
        ));
        assert!(!retained.matches(receipt.publication, [8; 32], receipt.checkpoint));
        assert!(!retained.matches(receipt.publication, receipt.challenge, [0; 32]));
        assert!(
            writer
                .retain_stage(staged.revision, receipt.clone(), || Ok(()))
                .is_err()
        );
        assert!(
            writer
                .finish_checked(
                    revision,
                    175,
                    DecisionKind::Commit {
                        drain_until_ms: 200
                    },
                    Some(receipt.clone()),
                    || Err("withdrawn"),
                )
                .is_err()
        );
        assert!(writer.marker()?.is_none());
        assert_eq!(writer.current()?.revision, revision);
        assert!(
            writer
                .retain_stage(
                    revision,
                    StageReceipt {
                        challenge: [8; 32],
                        ..receipt
                    },
                    || Ok(())
                )
                .is_err()
        );
        writer.finish(revision, 250, DecisionKind::Abort, None, || {})?;
        let checkpoint = writer.current()?.checkpoint;
        drop(writer);
        let writer = fixture.open(checkpoint, false)?;
        let view = writer.current()?;
        assert!(view.active == fixture.genesis);
        assert_eq!(
            view.completed
                .last()
                .ok_or("missing abort")?
                .progress
                .staged,
            1
        );
        Ok(())
    }

    #[test]
    fn recovery_export_contains_only_decided_rows_for_exact_recipient() -> TestResult {
        use super::super::recovery_export::RecoveryExport;

        let fixture = Fixture::new()?;
        let exchange = tempfile::tempdir()?;
        let export = RecoveryExport::open(exchange.path(), &fixture.scope)?;
        let mut writer = fixture.open(fixture.root_checkpoint(), true)?;
        let first = writer.reserve_at(
            writer.current()?.revision,
            &CANDIDATE.parse()?,
            100,
            100,
            |_| Ok(()),
        )?;
        export.publish(&writer.current()?)?;
        assert_eq!(std::fs::read_dir(exchange.path())?.count(), 0);

        let abort = writer.finish(
            writer.current()?.revision,
            250,
            DecisionKind::Abort,
            None,
            || {},
        )?;
        let next =
            writer.reserve_at(writer.current()?.revision, &NEXT.parse()?, 300, 100, |_| {
                Ok(())
            })?;
        export.publish(&writer.current()?)?;
        let name = format!(
            "client-recovery-{}.json",
            blake3::Hash::from_bytes(fixture.scope.commitment()?)
        );
        let path = exchange.path().join(name);
        let bundle: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(
            bundle["transitions"],
            serde_json::json!([{"offer": &first, "decision": &abort}])
        );

        let stage = StageReceipt {
            publication: 1,
            challenge: [7; 32],
            checkpoint: next.offer.staged_checkpoint(fixture.anchor)?,
            observed_at_ms: 325,
        };
        let revision = writer.retain_stage(writer.current()?.revision, stage.clone(), || Ok(()))?;
        let commit = writer.finish(
            revision,
            350,
            DecisionKind::Commit {
                drain_until_ms: 400,
            },
            Some(stage),
            || {},
        )?;
        let view = writer.current()?;
        export.publish(&view)?;
        let bundle: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        assert_eq!(
            bundle["transitions"],
            serde_json::json!([{"offer": first, "decision": abort}, {"offer": next, "decision": commit}])
        );
        let mut wrong = fixture.scope.clone();
        wrong.recipient_node = "different-recipient".into();
        assert!(
            RecoveryExport::open(exchange.path(), &wrong)?
                .publish(&view)
                .is_err()
        );
        assert_eq!(std::fs::read_dir(exchange.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn controller_lease_abort_lineage_and_independently_retained_floor() -> TestResult {
        let fixture = Fixture::new()?;
        let mut writer = fixture.open(fixture.root_checkpoint(), true)?;
        assert!(fixture.open(fixture.root_checkpoint(), false).is_err());
        let view = writer.current()?;
        let before = std::fs::read(fixture.directory.path().join(STATE))?;
        let target = CANDIDATE.parse()?;
        let offer = writer.reserve_at(view.revision, &target, 100, 100, |_| Ok(()))?;
        assert_eq!(offer.offer.candidate.generation, 2);
        assert!(
            writer
                .reserve_at(view.revision, &NEXT.parse()?, 100, 100, |_| Ok(()))
                .is_err()
        );
        let staged = writer.current()?;
        assert!(
            writer
                .finish(
                    staged.revision,
                    150,
                    DecisionKind::Commit {
                        drain_until_ms: 160
                    },
                    None,
                    || {},
                )
                .is_err()
        );
        assert!(
            writer
                .reserve_at(staged.revision, &NEXT.parse()?, 100, 100, |_| Ok(()))
                .is_err()
        );
        let abort = writer.finish(staged.revision, 250, DecisionKind::Abort, None, || {})?;
        assert_eq!(abort.decision.offer_digest, offer.offer.commitment()?);
        let closed = writer.current()?;
        assert_eq!(closed.active.generation, 1);
        assert_eq!(closed.next_generation()?, 3);
        assert!(
            writer
                .reserve_at(closed.revision, &target, 300, 100, |_| Ok(()))
                .is_err()
        );
        let next = writer.reserve_at(closed.revision, &NEXT.parse()?, 300, 100, |_| Ok(()))?;
        assert_eq!(next.offer.prior_lineage, abort.decision.commitment()?);
        let latest = writer.current()?.checkpoint;
        drop(writer);
        fixture.open(latest, false)?;
        std::fs::write(fixture.directory.path().join(STATE), before)?;
        assert!(fixture.open(latest, false).is_err());
        Ok(())
    }

    #[test]
    fn signer_writer_is_exclusive_across_journals_and_emergency_is_sticky() -> TestResult {
        let fixture = Fixture::new()?;
        let current = fixture.open(fixture.root_checkpoint(), true)?;
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let signer = LocatorSigner::open(
            fixture.directory.path(),
            fixture.scope.clone(),
            fixture.public.clone(),
        )?;
        assert!(
            Journal::open(
                dir.path(),
                signer,
                fixture.genesis.clone(),
                fixture.root_checkpoint(),
                true,
            )
            .is_err()
        );
        assert!(!dir.path().join(STATE).exists());
        current.withdraw()?;
        drop(current);
        assert!(fixture.open(fixture.root_checkpoint(), false).is_err());
        Ok(())
    }

    #[test]
    fn dedicated_file_requires_the_full_pin_and_refuses_hardlinks() -> TestResult {
        let fixture = Fixture::new()?;
        let mut wrong = fixture.public.clone();
        wrong[0] ^= 1;
        assert!(
            LocatorSigner::open(fixture.directory.path(), fixture.scope.clone(), wrong).is_err()
        );
        std::fs::hard_link(
            fixture.directory.path().join(KEY_FILE),
            fixture.directory.path().join("other-role.pk8"),
        )?;
        assert!(
            LocatorSigner::open(fixture.directory.path(), fixture.scope, fixture.public).is_err()
        );
        Ok(())
    }
}
