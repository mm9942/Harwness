//! Independently enrolled, all-required recipients of one plane. The primary
//! controller owns publication. Every recipient has its own signer, history,
//! probe, receipt and independently retained checkpoint. The Client and the
//! Internal plane share this state machine, never a membership or a signer.
use harw_node_listener::rollover::{
    CommitReceiptAction, CommitReceiptRequest, RolloverAdmission, RolloverAdmissionOwner,
    RolloverProbeOwner, RolloverProbeRoute,
};
use harw_node_transport::NodeVerifier;
use harw_protocol::onion_rollover::HandoverState;
use std::sync::Arc;
use tokio::sync::watch;

use super::{recovery_export::RecoveryExport, runtime::routes, store::View, *};

mod config;
#[cfg(feature = "onion-internal-probe")]
pub(super) mod internal;
mod policy;
#[path = "operator/removal.rs"]
mod removal;
mod review;
mod wal;
pub(crate) use config::Controller;
pub(super) use removal::remove;
pub(crate) use review::{Arguments, run};

const LIMIT: usize = 8;
const OUT_OF_SYNC: &str = "required recipient differs from the primary signed history";

/// The editable operational floor can advance. Signed identity, enrollment
/// generation, authority and export location are bound by the reviewed roster.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Participant {
    scope: RouteScope,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    journal_directory: PathBuf,
    recovery_directory: PathBuf,
    genesis: RouteVersion,
    joined_record: Digest,
    genesis_high_water: u64,
    joined_lineage: Digest,
    retained_checkpoint: Digest,
    #[serde(default)]
    provision: bool,
    #[serde(default)]
    reconcile: bool,
}

impl Participant {
    fn identity(&self) -> Result<Digest> {
        let bytes = serde_json::to_vec(&(
            "harw:required-recipient:role:v1",
            &self.scope,
            &self.recipient_public_key_hex,
            &self.authority_public_key_hex,
            &self.authority_directory,
            &self.journal_directory,
            &self.recovery_directory,
            &self.genesis,
            self.joined_record,
            self.genesis_high_water,
            self.joined_lineage,
        ))
        .map_err(|_| OUT_OF_SYNC)?;
        Ok(digest(&bytes))
    }

    fn key(&self) -> Result<Vec<u8>> {
        crate::session_listener::decode_hex(&self.authority_public_key_hex)
            .filter(|key| key.len() == AUTHORITY_KEY_BYTES)
            .ok_or("invalid recipient authority")
    }

    fn verify_join(&self, primary: &View, anchor: Digest) -> Result<()> {
        let joined = if self.genesis.generation == 1 {
            self.joined_record == anchor
                && primary.completed.first().map_or_else(
                    || &primary.active == &self.genesis,
                    |first| first.offer.offer.prior == self.genesis,
                )
        } else {
            primary.completed.iter().any(|entry| {
                entry.offer.offer.candidate == self.genesis
                    && entry.decision.as_ref().is_some_and(|decision| {
                        matches!(decision.decision.kind, DecisionKind::Commit { .. })
                            && decision.decision.commitment().ok() == Some(self.joined_record)
                    })
            })
        };
        if !joined || self.genesis_high_water < self.genesis.generation {
            return Err(OUT_OF_SYNC);
        }
        let mut lineage = self.joined_record;
        let mut generation = self.genesis.generation;
        for row in primary.completed.iter().filter(|row| {
            let at = row.offer.offer.candidate.generation;
            at > self.genesis.generation && at <= self.genesis_high_water
        }) {
            let signed = row.decision.as_ref().ok_or(OUT_OF_SYNC)?;
            if signed.decision.kind != DecisionKind::Abort
                || row.offer.offer.prior != self.genesis
                || row.offer.offer.prior_lineage != lineage
                || generation.checked_add(1) != Some(row.offer.offer.candidate.generation)
            {
                return Err(OUT_OF_SYNC);
            }
            generation = row.offer.offer.candidate.generation;
            lineage = signed.decision.commitment().map_err(|_| OUT_OF_SYNC)?;
        }
        if generation != self.genesis_high_water || lineage != self.joined_lineage {
            return Err(OUT_OF_SYNC);
        }
        Ok(())
    }

    fn open(self) -> Result<Member> {
        let export = RecoveryExport::open(&self.recovery_directory, &self.scope)?;
        let signer =
            LocatorSigner::open(&self.authority_directory, self.scope.clone(), self.key()?)?;
        let mut journal = Journal::open_recipient_at(
            &self.journal_directory,
            signer,
            self.genesis.clone(),
            self.genesis_high_water,
            self.retained_checkpoint,
            self.provision,
        )?;
        if self.reconcile {
            journal.reconcile()?;
        }
        journal.current()?;
        Ok(Member {
            journal,
            joined_high_water: self.genesis_high_water,
            skipped_aborts: Vec::new(),
            link: Client {
                export,
                owner: None,
                probes: None,
                active: None,
                next: None,
                stage: None,
            },
        })
    }
}

fn validate_storage<'a>(
    authority: &'a Path,
    journal: &'a Path,
    key: &[u8],
    config: &'a [Participant],
) -> Result<()> {
    let mut directories = vec![authority, journal];
    let mut keys = vec![digest(key)];
    for role in config {
        let pin = digest(&role.key()?);
        if keys.contains(&pin) {
            return Err("required recipient authorities cannot share a signer");
        }
        keys.push(pin);
        for path in [
            &role.authority_directory,
            &role.journal_directory,
            &role.recovery_directory,
        ] {
            if !path.is_absolute()
                || directories
                    .iter()
                    .any(|used| path.starts_with(used) || used.starts_with(path))
            {
                return Err("required recipient storage must be separate");
            }
            directories.push(path);
        }
    }
    Ok(())
}

pub(crate) fn controller_checkpoint(
    anchor: Digest,
    record: Digest,
    lineage: Digest,
    high_water: u64,
    pending: Option<Digest>,
) -> Digest {
    store::checkpoint(anchor, record, lineage, high_water, pending)
}

pub(crate) fn verify_enrollment(
    directory: &PrivateDirectory,
    remote: &Path,
    primary: &RouteScope,
    anchor: Digest,
    config: &[Participant],
) -> Result<()> {
    policy::verify_enrollment(directory, remote, primary, anchor, config)
}

type Probe = (RolloverProbeOwner, RolloverProbeRoute);
/// The live side of one recipient. A plane admits, exports and authorizes on
/// its own terms while the signed histories follow the same rules.
pub(super) trait Link: Sized {
    type Authority;
    type Lease;
    fn current(authority: &Self::Authority) -> Result<Self::Lease>;
    /// Forget the undecided attempt, then export and publish the journal.
    fn aborted(&mut self, journal: &Journal) -> Result<()>;
}

struct Member<L: Link = Client> {
    journal: Journal,
    joined_high_water: u64,
    skipped_aborts: Vec<RouteVersion>,
    link: L,
}

pub(super) struct Client {
    export: RecoveryExport,
    owner: Option<RolloverAdmissionOwner>,
    probes: Option<watch::Sender<Vec<RolloverProbeRoute>>>,
    active: Option<Probe>,
    next: Option<Probe>,
    stage: Option<RolloverStageObservation>,
}

impl Link for Client {
    type Authority = policy::Authorization;
    type Lease = (File, File);

    fn current(authority: &Self::Authority) -> Result<Self::Lease> {
        authority.current()
    }

    fn aborted(&mut self, journal: &Journal) -> Result<()> {
        self.next = None;
        self.stage = None;
        self.export.publish(&journal.current()?)?;
        self.publish(journal, false, false)
    }
}

impl Client {
    fn publish(&self, journal: &Journal, expose_pending: bool, drain: bool) -> Result<()> {
        let view = journal.current()?;
        if let Some(probes) = &self.probes {
            probes.send_replace(
                self.active
                    .iter()
                    .chain(self.next.iter())
                    .map(|(_, probe)| probe.clone())
                    .collect(),
            );
        }
        if let Some(owner) = &self.owner {
            owner.replace_durable_routes(routes(&view, expose_pending, drain));
        }
        Ok(())
    }
}

impl Member {
    fn probe(&self, offer: SignedOffer) -> Result<Probe> {
        RolloverProbeOwner::authorize(
            self.journal.scope(),
            self.journal.public_key(),
            self.journal.anchor()?,
            offer,
        )
        .map_err(|_| "invalid required recipient probe")
    }

    fn publish(&self, expose_pending: bool, drain: bool) -> Result<()> {
        self.link.publish(&self.journal, expose_pending, drain)
    }
}

impl<L: Link> Member<L> {
    fn abort(&mut self) -> Result<()> {
        let view = self.journal.current()?;
        if view.pending.is_some() {
            self.journal.abort(view.revision)?;
        }
        self.link.aborted(&self.journal)
    }

    fn unmatched<'a>(&self, main: &'a View, view: &View) -> Result<&'a [HandoverState]> {
        let first = main.completed.partition_point(|entry| {
            entry.offer.offer.candidate.generation <= self.joined_high_water
        });
        let mut history = main.completed[first..].iter();
        for state in view.completed.iter() {
            let other = history.next().ok_or(OUT_OF_SYNC)?;
            if other.offer.offer.prior != state.offer.offer.prior
                || other.offer.offer.candidate != state.offer.offer.candidate
                || !same_outcome(other.decision.as_ref(), state.decision.as_ref())
            {
                return Err(OUT_OF_SYNC);
            }
        }
        Ok(history.as_slice())
    }

    /// Check the exact signed prefixes even for an interrupted group without
    /// consuming a reservation or finishing a pending decision. A missing
    /// Commit is admissible only when its exact prepared decision was found
    /// in an independently verified group WAL after the primary CAS.
    fn verify_for_refresh(&self, main: &View, forward: bool) -> Result<View> {
        let view = self.journal.current()?;
        let unmatched = self.unmatched(main, &view)?;
        if let Some(pending) = &view.pending {
            let expected = unmatched
                .first()
                .map(|state| &state.offer)
                .or(main.pending.as_ref())
                .ok_or(OUT_OF_SYNC)?;
            if pending.offer.prior != expected.offer.prior
                || pending.offer.candidate != expected.offer.candidate
            {
                return Err(OUT_OF_SYNC);
            }
        }
        let mut active = &view.active;
        for entry in unmatched {
            if &entry.offer.offer.prior != active {
                return Err(OUT_OF_SYNC);
            }
            match entry.decision.as_ref().map(|signed| &signed.decision.kind) {
                Some(DecisionKind::Abort) => {}
                Some(DecisionKind::Commit { .. })
                    if forward && unmatched.len() == 1 && view.pending.is_some() =>
                {
                    active = &entry.offer.offer.candidate;
                }
                _ => return Err(OUT_OF_SYNC),
            }
        }
        if *active != main.active {
            return Err(OUT_OF_SYNC);
        }
        Ok(view)
    }

    fn verify_history(&self, main: &View) -> Result<()> {
        let view = self.journal.current()?;
        let mut history = self.unmatched(main, &view)?.iter();
        for target in &self.skipped_aborts {
            let other = history.next().ok_or(OUT_OF_SYNC)?;
            if other.offer.offer.candidate != *target
                || other.offer.offer.prior != view.active
                || !other
                    .decision
                    .as_ref()
                    .is_some_and(|row| row.decision.kind == DecisionKind::Abort)
            {
                return Err(OUT_OF_SYNC);
            }
        }
        let count = u64::try_from(self.skipped_aborts.len()).map_err(|_| OUT_OF_SYNC)?;
        if history.next().is_some()
            || main.active != view.active
            || Some(main.next_generation()?) != view.next_generation()?.checked_add(count)
            || view.pending.is_some()
        {
            return Err(OUT_OF_SYNC);
        }
        Ok(())
    }

    /// The primary can crash before one or more local reservations. Retain
    /// only the exact signed Abort suffix. Never infer a missing Commit.
    fn finish_abort(&mut self, primary: &View) -> Result<()> {
        if let Some(pending) = self.journal.current()?.pending {
            let aborted = primary.completed.iter().any(|entry| {
                entry.offer.offer.candidate == pending.offer.candidate
                    && entry.offer.offer.prior == pending.offer.prior
                    && entry
                        .decision
                        .as_ref()
                        .is_some_and(|d| d.decision.kind == DecisionKind::Abort)
            });
            if !aborted {
                return Err(OUT_OF_SYNC);
            }
            self.abort()?;
        }
        let next = self.journal.current()?.next_generation()?;
        self.skipped_aborts = primary
            .completed
            .iter()
            .filter(|entry| entry.offer.offer.candidate.generation >= next)
            .map(|entry| entry.offer.offer.candidate.clone())
            .collect();
        self.verify_history(primary)
    }

    /// Consume skipped numbers only against a currently authorized live
    /// predecessor. No stage is manufactured, no historical reservation is
    /// backdated, and no offer is published before its immediate Abort.
    fn consume_aborts(&mut self, predecessor: &OnionPublication) -> Result<()> {
        if self.skipped_aborts.is_empty() {
            return Ok(());
        }
        for target in &self.skipped_aborts {
            let view = self.journal.current()?;
            if view.next_generation()? != target.generation || view.pending.is_some() {
                return Err(OUT_OF_SYNC);
            }
            let reserved =
                self.journal
                    .reserve(view.revision, predecessor, &locator(target)?, 60_000)?;
            if reserved.offer.candidate != *target {
                return Err(OUT_OF_SYNC);
            }
            self.journal.abort(self.journal.current()?.revision)?;
        }
        self.skipped_aborts.clear();
        self.link.aborted(&self.journal)
    }
}

fn same_outcome(a: Option<&SignedDecision>, b: Option<&SignedDecision>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.decision.kind == b.decision.kind
                && (a.decision.kind == DecisionKind::Abort
                    || a.decision.decided_at_ms == b.decision.decided_at_ms)
        }
        _ => false,
    }
}

pub(super) struct Group<L: Link = Client> {
    authorization: Option<Arc<L::Authority>>,
    members: Vec<Member<L>>,
}

impl<L: Link> Default for Group<L> {
    fn default() -> Self {
        Self {
            authorization: None,
            members: Vec::new(),
        }
    }
}

impl<L: Link> Group<L> {
    pub(super) fn guard(&self) -> Result<Option<L::Lease>> {
        self.authorization
            .as_ref()
            .map(|approval| L::current(approval))
            .transpose()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Reserve the same candidate in every signed history. `each` receives the
    /// member together with its own offer.
    fn reserve(
        &mut self,
        offer: &SignedOffer,
        predecessor: &OnionPublication,
        mut each: impl FnMut(&mut Member<L>, SignedOffer) -> Result<()>,
    ) -> Result<()> {
        let Some(approval) = &self.authorization else {
            return Ok(());
        };
        let _guards = L::current(approval)?;
        let target = locator(&offer.offer.candidate)?;
        let lifetime = offer
            .offer
            .expires_at_ms
            .checked_sub(offer.offer.not_before_ms)
            .ok_or(OUT_OF_SYNC)?;
        for member in &mut self.members {
            member.consume_aborts(predecessor)?;
            let view = member.journal.current()?;
            if !offer.offer.is_live(now_ms()?)
                || view.active != offer.offer.prior
                || view.next_generation()? != offer.offer.candidate.generation
            {
                return Err(OUT_OF_SYNC);
            }
            let own = member
                .journal
                .reserve(view.revision, predecessor, &target, lifetime)?;
            if own.offer.candidate != offer.offer.candidate {
                return Err(OUT_OF_SYNC);
            }
            each(member, own)?;
        }
        Ok(())
    }

    pub(super) fn progress(&self) -> Result<(u16, u16, u16)> {
        self.progress_for(None)
    }

    pub(super) fn progress_for(&self, planned: Option<u64>) -> Result<(u16, u16, u16)> {
        let mut progress = (0, 0, 0);
        for member in &self.members {
            let view = member.journal.current()?;
            // A later Abort (including one still to be replayed locally)
            // cannot hide the active Commit or its late confirmation.
            let counts = member_progress(
                planned.unwrap_or(view.active.generation),
                member.joined_high_water,
                view.active.generation,
                view.active_handover().map(|state| state.progress),
                view.pending
                    .as_ref()
                    .map(|offer| (offer.offer.candidate.generation, view.staged)),
            )?;
            progress.0 += counts.0;
            progress.1 += counts.1;
            progress.2 += counts.2;
        }
        Ok(progress)
    }

    pub(super) fn abort(&mut self) -> Result<()> {
        for member in &mut self.members {
            member.abort()?;
        }
        Ok(())
    }
}

impl Group {
    pub(super) fn open(
        config: Vec<Participant>,
        primary: &mut Journal,
        verifier: &dyn NodeVerifier,
    ) -> Result<Self> {
        let Some(approval) = policy::Authorization::restore(primary, &config, verifier)? else {
            return Ok(Self::default());
        };
        let _guards = approval.current()?;
        validate_storage(
            &primary.authority_directory().path,
            &primary.directory().path,
            primary.public_key(),
            &config,
        )?;
        let initial = primary.current()?;
        let anchor = primary.anchor()?;
        for role in &config {
            role.verify_join(&initial, anchor)?;
        }
        let mut group = Self {
            authorization: Some(Arc::new(approval)),
            members: config
                .into_iter()
                .map(Participant::open)
                .collect::<Result<_>>()?,
        };
        group.recover(primary)?;
        // A restarted publisher has no live proof from any previous launch.
        let view = primary.current()?;
        if view.pending.is_some() {
            primary.abort(view.revision)?;
        }
        let main = primary.current()?;
        for member in &mut group.members {
            member.finish_abort(&main)?;
            let view = member.journal.current()?;
            member.link.export.publish(&view)?;
            member.link.active = view
                .active_handover()
                .map(|state| member.probe(state.offer.clone()))
                .transpose()?;
        }
        Ok(group)
    }

    pub(super) fn require_remote(&self, remote: &Path) -> Result<()> {
        let _guard = self.guard()?;
        if let Some(approval) = &self.authorization {
            approval.require_remote(remote)?;
        }
        Ok(())
    }

    pub(super) fn attach(&mut self, gate: RolloverAdmission) -> Result<RolloverAdmission> {
        let Some(approval) = self.authorization.clone() else {
            return Ok(gate);
        };
        let _guard = approval.current()?;
        let mut others = Vec::new();
        for member in &mut self.members {
            let view = member.journal.current()?;
            let (owner, child, _unused) = RolloverAdmissionOwner::from_durable_routes(
                member.journal.scope().clone(),
                member.journal.genesis_locator()?,
                routes(&view, false, false),
            )
            .map_err(|_| OUT_OF_SYNC)?;
            member.link.owner = Some(owner);
            let (sender, receiver) = watch::channel(Vec::new());
            member.link.probes = Some(sender);
            member.publish(false, false)?;
            others.push((child, receiver));
        }
        gate.with_required_recipients(
            approval.revision(),
            others,
            Arc::new(move || approval.current().is_ok()),
        )
        .map_err(|_| OUT_OF_SYNC)
    }

    pub(super) fn prepare(
        &mut self,
        offer: &SignedOffer,
        predecessor: &OnionPublication,
    ) -> Result<()> {
        self.reserve(offer, predecessor, |member, own| {
            member.link.next = Some(member.probe(own)?);
            member.link.stage = None;
            Ok(())
        })
    }

    pub(super) fn publish(&self, expose_pending: bool, drain: bool) -> Result<()> {
        if let Some(approval) = &self.authorization {
            let _guard = approval.current()?;
            for member in &self.members {
                member.publish(expose_pending, drain)?;
            }
        }
        Ok(())
    }

    pub(super) async fn ready(&mut self, candidate: &OnionPublication) -> Result<bool> {
        let Some(approval) = &self.authorization else {
            return Ok(true);
        };
        let _guard = approval.current()?;
        let mut ready = true;
        for member in &mut self.members {
            if member.link.stage.is_some() {
                let now = now_ms()?;
                if member
                    .journal
                    .current()?
                    .stage_until_ms
                    .is_none_or(|until| now > until)
                {
                    return Err("required recipient stage expired while waiting for quorum");
                }
                continue;
            }
            let Some(stage) = member
                .link
                .next
                .as_ref()
                .and_then(|(owner, _)| owner.staged())
            else {
                ready = false;
                continue;
            };
            let view = member.journal.current()?;
            member
                .journal
                .record_staged(view.revision, candidate, &stage)
                .await?;
            member.link.stage = Some(stage);
            member.publish(true, false)?;
        }
        Ok(ready)
    }

    pub(super) async fn receipt(
        &mut self,
        request: CommitReceiptRequest,
        expose_pending: bool,
        drain: bool,
    ) {
        let Some(approval) = &self.authorization else {
            return;
        };
        let Ok(_guard) = approval.current() else {
            return;
        };
        let Some(member) = self
            .members
            .iter_mut()
            .find(|m| m.journal.scope() == request.scope())
        else {
            return;
        };
        let (action, responder) = request.into_parts();
        let reply = match action {
            CommitReceiptAction::Read(id) => member.journal.read_confirmation(id).map_err(|_| ()),
            CommitReceiptAction::Confirm(evidence) => member
                .journal
                .confirm_client_committed(&evidence)
                .await
                .map(Some)
                .map_err(|_| ()),
        };
        if reply.as_ref().is_ok_and(Option::is_some)
            && member.publish(expose_pending, drain).is_err()
        {
            return;
        }
        let _ = responder.send(reply);
    }
}

fn member_progress(
    generation: u64,
    joined_high_water: u64,
    active: u64,
    commit: Option<harw_protocol::onion_rollover::HandoverProgress>,
    pending: Option<(u64, bool)>,
) -> Result<(u16, u16, u16)> {
    // Recipients enrolled on this route had no part in its Commit.
    if generation <= joined_high_water {
        return Ok((0, 0, 0));
    }
    if generation == active {
        let commit = commit.ok_or(OUT_OF_SYNC)?;
        return Ok((1, commit.staged, commit.committed));
    }
    let staged = pending.is_some_and(|(target, staged)| target == generation && staged);
    Ok((1, u16::from(staged), 0))
}

#[cfg(test)]
mod counts {
    use super::*;
    use harw_protocol::onion_rollover::HandoverProgress;

    #[test]
    fn late_ack_is_specific_to_the_active_generation() -> Result<()> {
        let commit = Some(HandoverProgress {
            required: 1,
            staged: 1,
            committed: 1,
        });
        let pending = Some((4, true));
        assert_eq!(member_progress(2, 1, 2, commit, pending)?, (1, 1, 1));
        assert_eq!(member_progress(3, 1, 2, commit, pending)?, (1, 0, 0));
        assert_eq!(member_progress(4, 1, 2, commit, pending)?, (1, 1, 0));
        assert_eq!(member_progress(5, 1, 2, commit, None)?, (1, 0, 0));
        assert_eq!(member_progress(2, 3, 2, None, None)?, (0, 0, 0));
        assert_eq!(member_progress(4, 3, 2, None, pending)?, (1, 1, 0));
        assert!(member_progress(2, 1, 2, None, None).is_err());
        Ok(())
    }
}
