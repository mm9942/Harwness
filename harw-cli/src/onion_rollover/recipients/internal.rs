//! Additional required peers of the independent Internal service. The probe
//! policy and the pinned peer registry alone select them. No Client membership,
//! human registry entry or Client signer grants anything here.
use super::*;
use std::future::poll_fn;
use std::task::Poll;

use data_encoding::HEXLOWER;
use harw_node_listener::internal_probe::{
    InternalCandidateOwner, InternalCandidateRoute, InternalCommitRequest, InternalProbeIntake,
    InternalStageObservation, InternalStageRequest,
};
use harw_node_transport::node_key_fingerprint;
use harw_protocol::onion_rollover::HandoverProgress;
use harw_types::NodeId;

use crate::onion_rollover::internal::{
    ProbePolicy, exports::Exports, recipient::can_enroll, retain_receipt,
};

#[cfg(test)]
mod tests;

const ROSTER: &str = "required-internal-recipients-v1.json";
const MAX_ROSTER: u64 = 128 * 1024;
/// A staging peer keeps two connections open, and the transport of one Internal
/// service admits eight. Together with the primary this allows four peers.
const INTERNAL_LIMIT: usize = 3;
const POLICY: &str = "additional Internal recipients differ from their independent peer policy";
const CHANGED: &str = "additional Internal recipients differ from the retained roster";
const BUSY: &str =
    "an unfinished rotation must be settled before the Internal recipients can change";
const STORAGE: &str = "additional Internal recipient storage overlaps another publisher";
const TOO_EARLY: &str = "additional Internal recipient cannot enroll at this generation yet";
const DENIED: &str = "Internal recipient membership, pin or policy changed";
const EXPIRED: &str = "required recipient stage expired while waiting for quorum";

/// One additional required peer as the operator configures it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::onion_rollover) struct Role {
    scope: RouteScope,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    journal_directory: PathBuf,
    exchange_directory: PathBuf,
    #[serde(default)]
    retained_checkpoint: Option<Digest>,
    #[serde(default)]
    provision: bool,
    #[serde(default)]
    reconcile: bool,
}

/// Where a recipient entered the signed history of the primary.
struct Join {
    genesis: RouteVersion,
    high_water: u64,
    record: Digest,
    lineage: Digest,
}

impl Join {
    fn of(role: &Participant) -> Self {
        Self {
            genesis: role.genesis.clone(),
            high_water: role.genesis_high_water,
            record: role.joined_record,
            lineage: role.joined_lineage,
        }
    }

    fn now(primary: &View, anchor: Digest) -> Result<Self> {
        let lineage = match primary.completed.last() {
            Some(row) => row
                .decision
                .as_ref()
                .ok_or(OUT_OF_SYNC)?
                .decision
                .commitment()
                .map_err(|_| OUT_OF_SYNC)?,
            None => anchor,
        };
        Ok(Self {
            genesis: primary.active.clone(),
            high_water: primary
                .next_generation()?
                .checked_sub(1)
                .ok_or(OUT_OF_SYNC)?,
            record: primary.active_record,
            lineage,
        })
    }
}

impl Role {
    fn joined(&self, join: &Join, floor: Digest) -> Participant {
        Participant {
            scope: self.scope.clone(),
            recipient_public_key_hex: self.recipient_public_key_hex.clone(),
            authority_public_key_hex: self.authority_public_key_hex.clone(),
            authority_directory: self.authority_directory.clone(),
            journal_directory: self.journal_directory.clone(),
            recovery_directory: self.exchange_directory.clone(),
            genesis: join.genesis.clone(),
            joined_record: join.record,
            genesis_high_water: join.high_water,
            joined_lineage: join.lineage,
            retained_checkpoint: floor,
            provision: false,
            reconcile: false,
        }
    }

    /// Whether this is exactly the role that was enrolled as `known`.
    fn is(&self, known: &Participant) -> Result<bool> {
        Ok(self
            .joined(&Join::of(known), known.retained_checkpoint)
            .identity()?
            == known.identity()?)
    }

    /// Enroll at the current route. The peer has to be able to mount the same
    /// role, otherwise it would block every rotation without ever confirming.
    fn enroll(&self, server: &[u8], join: &Join) -> Result<Participant> {
        if !can_enroll(
            &self.scope,
            &join.genesis,
            join.high_water,
            &HEXLOWER.encode(server),
            &self.recipient_public_key_hex,
            &self.authority_public_key_hex,
        ) {
            return Err(TOO_EARLY);
        }
        let mut role = self.joined(join, [0; 32]);
        let root = join
            .genesis
            .anchor_at_floor(&self.scope, digest(&role.key()?), join.high_water)
            .map_err(|_| TOO_EARLY)?;
        role.retained_checkpoint = store::checkpoint(root, root, root, join.high_water, None);
        if self
            .retained_checkpoint
            .is_some_and(|floor| floor != role.retained_checkpoint)
        {
            return Err(CHANGED);
        }
        Ok(role)
    }
}

/// The primary recipient and every directory that already has an owner.
pub(in crate::onion_rollover) struct Site<'a> {
    pub(in crate::onion_rollover) scope: &'a RouteScope,
    pub(in crate::onion_rollover) genesis: &'a RouteVersion,
    pub(in crate::onion_rollover) authority: &'a [u8],
    pub(in crate::onion_rollover) authority_directory: &'a Path,
    pub(in crate::onion_rollover) journal_directory: &'a Path,
    pub(in crate::onion_rollover) storage: Vec<&'a PathBuf>,
    pub(in crate::onion_rollover) plan: Option<&'a operator::Plan>,
}

/// Roles that match the probe policy, the pinned registry and the storage
/// rules. Checking them opens neither a journal nor a signer.
pub(in crate::onion_rollover) struct Reviewed {
    roles: Vec<Role>,
    intake: InternalProbeIntake,
}

impl Reviewed {
    pub(in crate::onion_rollover) fn check(
        roles: Vec<Role>,
        policy: &ProbePolicy,
        intake: &InternalProbeIntake,
        site: &Site<'_>,
    ) -> Result<Self> {
        let required = policy.additional();
        if roles.len() != required.len() || roles.len() > INTERNAL_LIMIT {
            return Err(POLICY);
        }
        // Only the directories and keys of the drafts are compared here.
        let draft = Join {
            genesis: site.genesis.clone(),
            high_water: site.genesis.generation,
            record: [0; 32],
            lineage: [0; 32],
        };
        let mut previous = vec![site.scope];
        let mut drafts = Vec::new();
        for (role, peer) in roles.iter().zip(required) {
            let scope = &role.scope;
            let key = canonical_key(&role.recipient_public_key_hex)?;
            let authority = canonical_key(&role.authority_public_key_hex)?;
            if scope.recipient_node != peer.recipient.as_str()
                || scope.enrollment_revision != peer.enrollment_revision.get()
                || scope.policy_revision != peer.policy_revision.get()
                || scope.plane != RolloverPlane::Internal
                || scope.deployment != site.scope.deployment
                || scope.service != site.scope.service
                || scope.node != site.scope.node
                || scope.tenant != site.scope.tenant
                || scope.transport_fingerprint != site.scope.transport_fingerprint
                || scope.commitment().is_err()
                || node_key_fingerprint(&key) != Some(scope.recipient_fingerprint)
                || authority.len() != AUTHORITY_KEY_BYTES
                || previous.iter().any(|other| {
                    other.recipient_node == scope.recipient_node
                        || other.recipient_fingerprint == scope.recipient_fingerprint
                })
                || !intake.admits_peer_pin(&peer.recipient, scope.recipient_fingerprint)
            {
                return Err(POLICY);
            }
            previous.push(scope);
            drafts.push(role.joined(&draft, [0; 32]));
        }
        validate_storage(
            site.authority_directory,
            site.journal_directory,
            site.authority,
            &drafts,
        )?;
        let paths = || drafts.iter().flat_map(Participant::storage_paths);
        if paths().any(|path| {
            site.storage
                .iter()
                .any(|used| path.starts_with(used) || used.starts_with(path))
        }) {
            return Err(STORAGE);
        }
        if let Some(plan) = site.plan {
            plan.separate_from(paths())?;
        }
        Ok(Self {
            roles,
            intake: intake.clone(),
        })
    }
}

/// The roster binds the exact text, so only one spelling is accepted.
fn canonical_key(text: &str) -> Result<Vec<u8>> {
    crate::session_listener::decode_hex(text)
        .filter(|key| HEXLOWER.encode(key) == text)
        .ok_or(POLICY)
}

/// Kept separately from the editable configuration, so an old or shortened one
/// cannot silently drop a required peer.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    version: u16,
    anchor: Digest,
    required: Vec<Participant>,
}

impl Roster {
    fn read(directory: &PrivateDirectory, anchor: Digest) -> Result<Option<Self>> {
        let roster = wal::read::<Self>(directory, ROSTER, MAX_ROSTER)?;
        if roster.as_ref().is_some_and(|roster| {
            roster.version != VERSION
                || roster.anchor != anchor
                || roster.required.is_empty()
                || roster.required.len() > INTERNAL_LIMIT
        }) {
            return Err(CHANGED);
        }
        Ok(roster)
    }

    fn stamp(directory: &PrivateDirectory) -> Result<Option<Digest>> {
        directory.still_owned()?;
        let Some(file) = directory.file(ROSTER)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(MAX_ROSTER + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CHANGED)?;
        if bytes.len() as u64 > MAX_ROSTER {
            return Err(CHANGED);
        }
        Ok(Some(digest(&bytes)))
    }
}

/// The configured roles matched against the retained roster. Kept roles keep
/// their order, new ones follow at the end.
struct Selection {
    /// Exactly what the roster retains, with the original enrollment floors.
    stored: Vec<Participant>,
    /// The same roles with the floor and the recovery choice of this start.
    runtime: Vec<Participant>,
    added: usize,
    removed: Vec<Participant>,
}

impl Selection {
    fn new(
        roles: &[Role],
        known: Vec<Participant>,
        server: &[u8],
        primary: &View,
        anchor: Digest,
    ) -> Result<Self> {
        let mut remaining = known.into_iter();
        let mut selection = Self {
            stored: Vec::new(),
            runtime: Vec::new(),
            added: 0,
            removed: Vec::new(),
        };
        for role in roles {
            let mut skipped = Vec::new();
            let mut found = None;
            for entry in remaining.by_ref() {
                if role.is(&entry)? {
                    found = Some(entry);
                    break;
                }
                skipped.push(entry);
            }
            selection.removed.append(&mut skipped);
            if let Some(entry) = found {
                // An interrupted enrollment never reached the roster. A role
                // that did is only opened with its own retained checkpoint.
                if role.provision || selection.added != 0 {
                    return Err(CHANGED);
                }
                let mut current = entry.clone();
                current.retained_checkpoint = role
                    .retained_checkpoint
                    .ok_or("additional Internal recipient requires its independent checkpoint")?;
                current.reconcile = role.reconcile;
                selection.stored.push(entry);
                selection.runtime.push(current);
            } else {
                if !role.provision || role.reconcile {
                    return Err(CHANGED);
                }
                let entry = role.enroll(server, &Join::now(primary, anchor)?)?;
                selection.added += 1;
                selection.stored.push(entry.clone());
                selection.runtime.push(entry);
            }
        }
        selection.removed.extend(remaining);
        if selection.added != 0 && !selection.removed.is_empty() {
            return Err(CHANGED);
        }
        Ok(selection)
    }

    fn changes(&self) -> bool {
        self.added != 0 || !self.removed.is_empty()
    }
}

impl Participant {
    fn open_internal(&self) -> Result<Member<Peer>> {
        let exchange = PrivateDirectory::open(&self.recovery_directory)?;
        let signer = || {
            LocatorSigner::open_scoped(
                &self.authority_directory,
                self.scope.clone(),
                self.key()?,
                RolloverPlane::Internal,
                &self.scope.service,
            )
        };
        let mut journal = Journal::open_recipient_at(
            &self.journal_directory,
            signer()?,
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
            link: Peer {
                // The journal owns the custody lock now. This second handle
                // only signs the private decisions of a group in advance.
                signer: signer()?,
                exports: Exports::new(exchange, self.scope.clone()),
                prior: None,
                active: None,
                next: None,
                stage: None,
                reply: None,
            },
        })
    }

    /// The public role for the peer's own enrollment.
    fn export_role(&self, server: &[u8]) -> Result<()> {
        let id = self.scope.commitment().map_err(|_| OUT_OF_SYNC)?;
        let name = format!("agent-role-{}.json", HEXLOWER.encode(&id));
        let public = serde_json::json!({
            "version": VERSION,
            "scope": self.scope,
            "genesis": self.genesis,
            "genesis_high_water": self.genesis_high_water,
            "server_public_key_hex": HEXLOWER.encode(server),
            "recipient_public_key_hex": self.recipient_public_key_hex,
            "authority_public_key_hex": self.authority_public_key_hex,
        });
        let directory = PrivateDirectory::open(&self.recovery_directory)?;
        match wal::read::<serde_json::Value>(&directory, &name, MAX_ROSTER)? {
            Some(prior) if prior == public => Ok(()),
            Some(_) => Err("another public role already exists for this Internal recipient"),
            None => wal::write(&directory, &name, &public),
        }
    }

    /// Every Commit since its enrollment that this recipient never confirmed,
    /// as the superseded version with the commitment of the primary's Commit.
    /// An unreadable journal confirms nothing.
    fn unconfirmed(&self, primary: &View) -> Result<Vec<(RouteVersion, Digest)>> {
        let own = self
            .open_internal()
            .and_then(|member| member.journal.current())
            .ok();
        let mut rows = Vec::new();
        for state in primary.completed.iter() {
            let offer = &state.offer.offer;
            let decision = &state.decision.as_ref().ok_or(OUT_OF_SYNC)?.decision;
            if !matches!(decision.kind, DecisionKind::Commit { .. })
                || offer.candidate.generation <= self.genesis_high_water
            {
                continue;
            }
            let confirmed = own.as_ref().is_some_and(|own| {
                own.completed.iter().any(|entry| {
                    entry.offer.offer.candidate == offer.candidate
                        && same_outcome(entry.decision.as_ref(), state.decision.as_ref())
                        && entry.progress.committed == entry.progress.required
                })
            });
            if !confirmed {
                rows.push((
                    offer.prior.clone(),
                    decision.commitment().map_err(|_| OUT_OF_SYNC)?,
                ));
            }
        }
        Ok(rows)
    }
}

type Current = dyn Fn() -> bool + Send + Sync;

/// The reviewed roster, the controller settings and the pins it was opened
/// with. A change of any of them fences every additional recipient at once.
pub(in crate::onion_rollover) struct Approval {
    controller: PrivateDirectory,
    roster: Digest,
    settings: Box<Current>,
    intake: InternalProbeIntake,
    pins: Vec<(NodeId, Digest)>,
}

impl Approval {
    fn current(&self) -> Result<()> {
        self.controller.still_owned()?;
        if self.controller.file("controller-v1.withdrawn")?.is_some()
            || Roster::stamp(&self.controller)? != Some(self.roster)
            || !(self.settings)()
            || !self
                .pins
                .iter()
                .all(|(node, key)| self.intake.admits_peer_pin(node, *key))
        {
            return Err(DENIED);
        }
        Ok(())
    }
}

pub(in crate::onion_rollover) struct Peer {
    signer: LocatorSigner,
    exports: Exports,
    /// The superseded route. It ends with its publisher, not at the cutover.
    prior: Option<InternalCandidateOwner>,
    active: Option<InternalCandidateOwner>,
    next: Option<InternalCandidateOwner>,
    stage: Option<InternalStageObservation>,
    /// The request whose authenticated channel keeps the stage usable.
    reply: Option<InternalStageRequest>,
}

impl Link for Peer {
    type Authority = Approval;
    type Lease = ();

    fn current(authority: &Self::Authority) -> Result<Self::Lease> {
        authority.current()
    }

    fn aborted(&mut self, journal: &Journal) -> Result<()> {
        self.next = None;
        self.stage = None;
        self.reply = None;
        let view = journal.current()?;
        if view.completed.last().is_some_and(|state| {
            state
                .decision
                .as_ref()
                .is_some_and(|signed| signed.decision.kind == DecisionKind::Abort)
        }) {
            self.publish(&view);
        }
        Ok(())
    }
}

impl Peer {
    /// Export the last decided handover. A failed write stays pending in
    /// `Exports` and never changes the durable decision.
    fn publish(&mut self, view: &View) {
        let Some(state) = view.completed.last() else {
            return;
        };
        let _ = self.exports.decision(state);
        let _ = self.exports.history(&view.completed);
        if view.pending.is_none() {
            let _ = self.exports.latest(state);
        }
    }
}

/// What the live side of one member delivered.
pub(in crate::onion_rollover) enum Event {
    Stage(InternalStageRequest),
    Confirmation(InternalCommitRequest),
    /// A failed export is due for its next attempt.
    Export,
}

/// Whether the durable stage still has its live channel and an open request.
pub(in crate::onion_rollover) fn is_held(
    stage: Option<&InternalStageObservation>,
    reply: Option<&InternalStageRequest>,
    offer: Digest,
    publication: &OnionPublication,
) -> bool {
    stage.is_some_and(|stage| stage.receipt(offer, publication).is_some())
        && reply.is_some_and(|request| request.receipt(offer, publication).is_some())
}

/// Answer a repeated lookup of a durable stage. When the held channel is gone,
/// the lookup takes its place. The original observation time never changes.
pub(in crate::onion_rollover) fn renew(
    stage: &mut InternalStageObservation,
    reply: &mut Option<InternalStageRequest>,
    request: InternalStageRequest,
    offer: Digest,
    publication: &OnionPublication,
) {
    if is_held(Some(&*stage), reply.as_ref(), offer, publication) {
        request.finish(true);
        return;
    }
    if let Some(old) = reply.take() {
        old.finish(true);
    }
    if stage.renew(&request) {
        *reply = Some(request);
    } else {
        request.finish(true);
    }
}

/// Sign the Commit of one recipient without releasing it. The checks repeat
/// those of a single recipient's commit on this plane.
#[allow(clippy::too_many_arguments)]
fn prepare(
    journal: &Journal,
    signer: &LocatorSigner,
    revision: Digest,
    predecessor: &OnionPublication,
    candidate: &OnionPublication,
    stage: &InternalStageObservation,
    decided_at_ms: u64,
    drain_until_ms: u64,
) -> Result<wal::Prepared> {
    let view = journal.current()?;
    let anchor = journal.anchor()?;
    let pending = view.pending.as_ref().ok_or("group reservation absent")?;
    let offer = &pending.offer;
    let commitment = offer.commitment().map_err(|_| "invalid locator offer")?;
    let Some((_, checkpoint, Some(observed_at_ms))) = stage.receipt(commitment, candidate) else {
        return Err("Agent rollover needs a live authenticated stage submission");
    };
    let scope = journal.scope();
    let now = now_ms()?;
    if scope.plane != RolloverPlane::Internal
        || signer.scope != *scope
        || signer.public_key() != journal.public_key()
        || view.revision != revision
        || !matches_publication(scope, &view.active, predecessor)
        || !matches_publication(scope, &offer.candidate, candidate)
        || !view.staged
        || Ok(checkpoint) != offer.staged_checkpoint(anchor)
        || view.stage_until_ms != observed_at_ms.checked_add(STAGE_FRESHNESS_MS)
        || now
            .checked_sub(observed_at_ms)
            .is_none_or(|age| age > STAGE_FRESHNESS_MS)
        || !offer.is_live(now)
        || !offer.is_live(decided_at_ms)
        || decided_at_ms > now
        || decided_at_ms < observed_at_ms
        || drain_until_ms
            .checked_sub(decided_at_ms)
            .is_none_or(|ms| ms > MAX_OFFER_LIFETIME_MS)
    {
        return Err("group commit lacks a current stage or matching deadline");
    }
    let decision_epoch = u64::try_from(view.completed.len())
        .ok()
        .and_then(|epoch| epoch.checked_add(1))
        .ok_or("rollover decision epoch exhausted")?;
    let decision = signer.decision(
        pending,
        RouteDecision {
            version: VERSION,
            offer_digest: commitment,
            rotation_id: offer.rotation_id,
            candidate_generation: offer.candidate.generation,
            decided_at_ms,
            decision_epoch,
            kind: DecisionKind::Commit { drain_until_ms },
        },
    )?;
    Ok(wal::Prepared {
        anchor,
        revision,
        decision,
    })
}

fn label(journal: &Journal) -> String {
    recipient_label(journal.scope()).unwrap_or_else(|_| "unknown".to_owned())
}

impl Group<Peer> {
    /// Without a configured role and a retained roster this neither reads
    /// further state nor writes anything.
    pub(in crate::onion_rollover) fn open_internal(
        reviewed: Reviewed,
        primary: &mut Journal,
        settings: Box<Current>,
    ) -> Result<Self> {
        let Reviewed { roles, intake } = reviewed;
        let directory = primary.directory().duplicate()?;
        let anchor = primary.anchor()?;
        let roster = Roster::read(&directory, anchor)?;
        if roles.is_empty() {
            if roster.is_some() || directory.file(wal::NAME)?.is_some() {
                return Err(
                    "the last additional Internal recipient cannot be removed; restore its policy and controller entry",
                );
            }
            return Ok(Self::default());
        }
        let main = primary.current()?;
        let server = intake.local_public_key().to_vec();
        let known = roster.map_or_else(Vec::new, |roster| roster.required);
        let mut selection = Selection::new(&roles, known, &server, &main, anchor)?;
        if selection.changes() && (main.pending.is_some() || directory.file(wal::NAME)?.is_some()) {
            return Err(BUSY);
        }
        for role in &selection.runtime {
            role.verify_join(&main, anchor)?;
        }
        let first_added = selection.runtime.len().saturating_sub(selection.added);
        let mut members = Vec::new();
        for (index, role) in selection.runtime.iter_mut().enumerate() {
            let added = index >= first_added;
            if added {
                // The journal is written before the roster. After a crash in
                // between, the same start continues with the empty journal.
                role.provision = PrivateDirectory::open(&role.journal_directory)?
                    .file("controller.lock")?
                    .is_none();
            }
            let member = role.open_internal()?;
            if added {
                let view = member.journal.current()?;
                if view.pending.is_some()
                    || !view.completed.is_empty()
                    || view.active != main.active
                    || view.checkpoint != role.retained_checkpoint
                {
                    return Err(CHANGED);
                }
            }
            members.push(member);
        }
        // The key of a version whose replacement a removed peer never
        // confirmed must not become disposable through the removal.
        for role in &selection.removed {
            for (prior, record) in role.unconfirmed(&main)? {
                retention::hold(&directory, anchor, &prior, record)?;
            }
        }
        if selection.changes() {
            wal::write(
                &directory,
                ROSTER,
                &Roster {
                    version: VERSION,
                    anchor,
                    required: selection.stored.clone(),
                },
            )?;
        }
        for (index, role) in selection.stored.iter().enumerate() {
            let recipient = recipient_label(&role.scope)?;
            if index >= first_added {
                tracing::info!(
                    recipient,
                    checkpoint = %blake3::Hash::from_bytes(role.retained_checkpoint),
                    "additional Internal recipient enrolled"
                );
            }
            // The roster already decides. A later start repeats this export.
            if let Err(error) = role.export_role(&server) {
                tracing::warn!(
                    error,
                    recipient,
                    "public Internal recipient role could not be exported"
                );
            }
        }
        let mut pins = Vec::new();
        for role in &selection.stored {
            pins.push((
                NodeId::try_from_str(&role.scope.recipient_node).map_err(|_| DENIED)?,
                role.scope.recipient_fingerprint,
            ));
        }
        let approval = Approval {
            roster: Roster::stamp(&directory)?.ok_or(CHANGED)?,
            controller: directory,
            settings,
            intake,
            pins,
        };
        approval.current()?;
        let mut group = Self {
            authorization: Some(Arc::new(approval)),
            members,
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
            for state in view.completed.iter() {
                let _ = member.link.exports.decision(state);
            }
            member.link.publish(&view);
        }
        Ok(group)
    }

    /// Reopen the committed route of every member that took part in it. A peer
    /// that joined on this route has nothing to read or confirm there.
    pub(in crate::onion_rollover) fn recover_routes(
        &mut self,
        intake: &InternalProbeIntake,
        primary: InternalCandidateRoute,
        current: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> Result<InternalCandidateRoute> {
        const UNAVAILABLE: &str = "committed required Agent route could not be recovered";
        let mut routes = Vec::new();
        for member in &mut self.members {
            let view = member.journal.current()?;
            let Some(state) = view.active_handover() else {
                continue;
            };
            let (owner, route) = intake
                .authorize_required_candidate(
                    &primary,
                    member.journal.scope(),
                    member.journal.public_key(),
                    member.journal.anchor()?,
                    state.offer.clone(),
                    Some(state.decision.as_ref().ok_or(OUT_OF_SYNC)?),
                    current.clone(),
                )
                .map_err(|_| UNAVAILABLE)?;
            member.link.active = Some(owner);
            routes.push(route);
        }
        primary.with_required(routes).map_err(|_| UNAVAILABLE)
    }

    /// Reserve the candidate for every member and authorize its own route
    /// next to the primary one.
    pub(in crate::onion_rollover) fn prepare_routes(
        &mut self,
        intake: &InternalProbeIntake,
        primary: InternalCandidateRoute,
        offer: &SignedOffer,
        predecessor: &OnionPublication,
        current: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> Result<InternalCandidateRoute> {
        const REFUSED: &str = "required Agent probe policy cannot be established";
        let mut routes = Vec::new();
        self.reserve(offer, predecessor, |member, own| {
            let (owner, route) = intake
                .authorize_required_candidate(
                    &primary,
                    member.journal.scope(),
                    member.journal.public_key(),
                    member.journal.anchor()?,
                    own,
                    None,
                    current.clone(),
                )
                .map_err(|_| REFUSED)?;
            member.link.next = Some(owner);
            member.link.stage = None;
            member.link.reply = None;
            routes.push(route);
            Ok(())
        })?;
        primary.with_required(routes).map_err(|_| REFUSED)
    }

    /// Hand each peer its own undecided offer. The caller still holds the
    /// consent for the primary offer.
    pub(in crate::onion_rollover) fn offer(&mut self) -> Result<()> {
        for member in &mut self.members {
            let offer = member.journal.current()?.pending.ok_or(OUT_OF_SYNC)?;
            member.link.exports.latest(&HandoverState {
                offer,
                decision: None,
                progress: HandoverProgress {
                    required: 1,
                    staged: 0,
                    committed: 0,
                },
            })?;
        }
        Ok(())
    }

    /// The next request or due export of any member, at most one at a time, so
    /// that dropping this future loses nothing. Closed receivers are skipped.
    /// Stage requests stay queued unless the caller is collecting them.
    pub(in crate::onion_rollover) async fn next(&mut self, staging: bool) -> (usize, Event) {
        let mut lanes = Vec::new();
        for member in &mut self.members {
            let Peer {
                exports,
                prior,
                active,
                next,
                ..
            } = &mut member.link;
            let exports: &Exports = exports;
            lanes.push((Box::pin(exports.due()), next, [active, prior]));
        }
        poll_fn(|cx| {
            for (index, (due, next, committed)) in lanes.iter_mut().enumerate() {
                if let Some(owner) = &mut **next {
                    if staging && let Poll::Ready(Some(request)) = owner.poll_stage(cx) {
                        return Poll::Ready((index, Event::Stage(request)));
                    }
                    if let Poll::Ready(Some(request)) = owner.poll_confirmation(cx) {
                        return Poll::Ready((index, Event::Confirmation(request)));
                    }
                }
                for owner in committed.iter_mut() {
                    if let Some(owner) = &mut **owner
                        && let Poll::Ready(Some(request)) = owner.poll_confirmation(cx)
                    {
                        return Poll::Ready((index, Event::Confirmation(request)));
                    }
                }
                if due.as_mut().poll(cx).is_ready() {
                    return Poll::Ready((index, Event::Export));
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Retain the stage of one member. With `hold` its channel stays open until
    /// the decision, otherwise it is answered at once. Returns whether the
    /// durable stage is new.
    pub(in crate::onion_rollover) fn stage(
        &mut self,
        index: usize,
        request: InternalStageRequest,
        publication: &OnionPublication,
        hold: bool,
    ) -> Result<bool> {
        let member = self.members.get_mut(index).ok_or(OUT_OF_SYNC)?;
        let view = member.journal.current()?;
        let offer = view.pending.ok_or(OUT_OF_SYNC)?;
        let observation = request.observation();
        match member
            .journal
            .resolve_internal_stage(view.revision, publication, &request)
        {
            Ok(retained) if retained != view.revision => {
                if hold {
                    member.link.stage = observation;
                    member.link.reply = Some(request);
                } else {
                    request.finish(true);
                }
                member.link.exports.latest(&HandoverState {
                    offer,
                    decision: None,
                    progress: HandoverProgress {
                        required: 1,
                        staged: 1,
                        committed: 0,
                    },
                })?;
                Ok(true)
            }
            Ok(_) => {
                let commitment = offer.offer.commitment().map_err(|_| OUT_OF_SYNC)?;
                match member.link.stage.as_mut() {
                    Some(stage) if hold => renew(
                        stage,
                        &mut member.link.reply,
                        request,
                        commitment,
                        publication,
                    ),
                    _ => request.finish(true),
                }
                Ok(false)
            }
            Err(error) => {
                request.finish(false);
                tracing::warn!(
                    error,
                    recipient = label(&member.journal),
                    "required Agent stage receipt could not be retained"
                );
                Ok(false)
            }
        }
    }

    /// The offers of all members once each has a durable stage. An expired one
    /// can no longer become part of a decision and ends the attempt.
    fn staged(&self) -> Result<Option<Vec<Digest>>> {
        let now = now_ms()?;
        let mut offers = Some(Vec::new());
        for member in &self.members {
            let view = member.journal.current()?;
            let pending = view.pending.ok_or(OUT_OF_SYNC)?;
            if view.stage_until_ms.is_some_and(|until| now > until) {
                return Err(EXPIRED);
            }
            if !view.staged {
                offers = None;
            } else if let Some(offers) = &mut offers {
                offers.push(pending.offer.commitment().map_err(|_| OUT_OF_SYNC)?);
            }
        }
        Ok(offers)
    }

    /// Whether every member is staged on a channel that is still live.
    pub(in crate::onion_rollover) fn ready(&self, publication: &OnionPublication) -> Result<bool> {
        self.guard()?;
        Ok(self.staged()?.is_some_and(|offers| {
            self.members.iter().zip(offers).all(|(member, offer)| {
                is_held(
                    member.link.stage.as_ref(),
                    member.link.reply.as_ref(),
                    offer,
                    publication,
                )
            })
        }))
    }

    /// Commit the primary and every member as one decision. Without members
    /// this is the commit of the single recipient.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::onion_rollover) fn commit_internal(
        &mut self,
        primary: &mut Journal,
        signer: Option<&LocatorSigner>,
        revision: Digest,
        predecessor: &OnionPublication,
        candidate: &OnionPublication,
        stage: &InternalStageObservation,
        drain_ms: u64,
        fence: impl FnOnce(),
    ) -> Result<SignedDecision> {
        let Some(approval) = &self.authorization else {
            return primary.commit_internal(
                revision,
                predecessor,
                candidate,
                stage,
                drain_ms,
                fence,
            );
        };
        approval.current()?;
        let signer = signer.ok_or(OUT_OF_SYNC)?;
        let directory = primary.directory().duplicate()?;
        if directory.file(wal::NAME)?.is_some() {
            return Err(wal::UNCERTAIN);
        }
        let now = now_ms()?;
        let deadline = now.checked_add(drain_ms).ok_or(OUT_OF_SYNC)?;
        let pending = primary.current()?.pending.ok_or(OUT_OF_SYNC)?;
        let mut intent = wal::Intent {
            version: VERSION,
            candidate: pending.offer.candidate,
            primary: prepare(
                primary,
                signer,
                revision,
                predecessor,
                candidate,
                stage,
                now,
                deadline,
            )?,
            participants: Vec::new(),
        };
        for member in &self.members {
            intent.participants.push(prepare(
                &member.journal,
                &member.link.signer,
                member.journal.current()?.revision,
                predecessor,
                candidate,
                member.link.stage.as_ref().ok_or(OUT_OF_SYNC)?,
                now,
                deadline,
            )?);
        }
        if intent.verify(primary, self)? {
            return Err(wal::UNCERTAIN);
        }
        wal::write(&directory, wal::NAME, &intent)?;
        let current = |record: &wal::Prepared, stage: &InternalStageObservation, at: u64| {
            stage
                .receipt(record.decision.decision.offer_digest, candidate)
                .and_then(|(_, _, observed)| at.checked_sub(observed?))
                .is_some_and(|age| age <= STAGE_FRESHNESS_MS)
        };
        self.release(
            primary,
            revision,
            &intent,
            now,
            |group, at| {
                predecessor.is_live()
                    && candidate.is_live()
                    && current(&intent.primary, stage, at)
                    && intent
                        .participants
                        .iter()
                        .zip(&group.members)
                        .all(|(record, member)| {
                            member
                                .link
                                .stage
                                .as_ref()
                                .is_some_and(|stage| current(record, stage, at))
                        })
            },
            |_| {
                fence();
                Ok(())
            },
        )?;
        Ok(intent.primary.decision)
    }

    /// Answer the held stage requests after the decision is durable.
    pub(in crate::onion_rollover) fn answer(&mut self) {
        for member in &mut self.members {
            if let Some(request) = member.link.reply.take() {
                request.finish(true);
            }
            member.link.stage = None;
        }
    }

    /// Open every member's committed route with its own signed decision.
    pub(in crate::onion_rollover) fn activate(
        &mut self,
        publication: &OnionPublication,
    ) -> Result<()> {
        for member in &mut self.members {
            let view = member.journal.current()?;
            let decision = view
                .active_handover()
                .and_then(|state| state.decision.as_ref())
                .ok_or(OUT_OF_SYNC)?;
            let owner = member.link.next.take().ok_or(OUT_OF_SYNC)?;
            owner
                .activate(publication, decision)
                .map_err(|_| "required Agent candidate could not be activated")?;
            member.link.prior = member.link.active.replace(owner);
        }
        Ok(())
    }

    /// Export the decided handover of every member.
    pub(in crate::onion_rollover) fn publish_decided(&mut self) -> Result<()> {
        for member in &mut self.members {
            let view = member.journal.current()?;
            member.link.publish(&view);
        }
        Ok(())
    }

    /// Serve one confirmation or repeat the failed exports of one member.
    pub(in crate::onion_rollover) fn serve(&mut self, index: usize, event: Event) {
        // Dropping a request refuses it.
        if self.guard().is_err() && !matches!(event, Event::Export) {
            return;
        }
        let Some(member) = self.members.get_mut(index) else {
            return;
        };
        match event {
            Event::Stage(request) => request.finish(false),
            Event::Confirmation(request) => match retain_receipt(&mut member.journal, request) {
                None => {}
                Some(Ok(ack)) => {
                    if let Ok(view) = member.journal.current()
                        && view.pending.is_none()
                        && let Some(state) = view.completed.last()
                        && state.offer.offer.commitment().ok() == Some(ack.offer_digest)
                    {
                        // A failure stays pending and is reported below.
                        let _ = member.link.exports.latest(state);
                    }
                }
                Some(Err(error)) => tracing::warn!(
                    error,
                    recipient = label(&member.journal),
                    "required Agent commit confirmation could not be retained"
                ),
            },
            Event::Export => match member.journal.current() {
                Ok(view) => member
                    .link
                    .exports
                    .retry(&view.completed, view.pending.is_some()),
                Err(_) => member.link.exports.defer(),
            },
        }
    }

    /// Finish what an ended attempt left open. A written group decision is
    /// completed or aborted as a whole. Without one, only offers whose primary
    /// was closed without a Commit are aborted.
    pub(in crate::onion_rollover) fn settle(&mut self, primary: &mut Journal) -> Result<()> {
        if self.members.is_empty() {
            return Ok(());
        }
        if primary.directory().file(wal::NAME)?.is_some() {
            return self.recover(primary);
        }
        let main = primary.current()?;
        for member in &mut self.members {
            let Some(pending) = member.journal.current()?.pending else {
                continue;
            };
            if main.pending.is_some() || main.active == pending.offer.candidate {
                return Err(OUT_OF_SYNC);
            }
            member.abort()?;
        }
        Ok(())
    }

    /// Whether the missing exports of any member changed since the last call.
    pub(in crate::onion_rollover) fn take_export_change(&mut self) -> bool {
        self.members.iter_mut().fold(false, |changed, member| {
            member.link.exports.take_change() | changed
        })
    }

    /// Add the missing exports of the members to those of the primary.
    pub(in crate::onion_rollover) fn pending_exports(&self, own: String) -> String {
        let mut missing = Vec::new();
        for member in &self.members {
            let pending = member.link.exports.pending().to_string();
            if pending != "none" {
                missing.push(format!("{}: {pending}", label(&member.journal)));
            }
        }
        if missing.is_empty() {
            return own;
        }
        if own != "none" {
            missing.insert(0, own);
        }
        missing.join("; ")
    }
}
