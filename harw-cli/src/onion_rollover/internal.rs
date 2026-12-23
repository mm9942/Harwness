//! Operator-enabled, make-before-break handover of an independent Agent locator.

use std::future::{Future, pending};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, write_atomic_at_with_outcome};
use harw_node_listener::internal_probe::{
    InternalCandidateOwner, InternalCommitRequest, InternalProbeIntake,
};
use harw_onion::{
    AcceptLimits, OnionCandidatePublisher, OnionServer, OnionServerConfig, OnionServiceManager,
    OnionServiceSpec, OnionSupervisor,
};
use harw_protocol::onion_rollover::{
    CommittedAck, HandoverProgress, HandoverState, MAX_ROLLOVER_STATE, RecipientObservation,
    RecipientProgress,
};
use harw_types::{ContentDigest, NodeId, TenantId};
use tokio::{sync::watch, task::JoinHandle};

use super::recipients::Group;
use super::recipients::internal::{Event, Peer, Reviewed, Role, Site, is_held, renew};
use super::{store::checkpoint, *};

#[cfg(target_os = "linux")]
pub(crate) mod recipient;

pub(super) mod exports;
#[path = "backup/internal.rs"]
pub(super) mod key_recovery;
pub(crate) const CONFIG_ENV: &str = "HARW_AGENT_INTERNAL_ROLLOVER_CONFIG";
const CONFIG_LIMIT: u64 = 128 * 1024;
const PUBLICATION_BUDGET: Duration = Duration::from_secs(600);
const OFFER_FILE: &str = "agent-onion-rollover-v1.json";
const ACTIVE_FILE: &str = "agent-onion-active-v1";

/// The independent Agent settings pin the exact installed registry and the
/// peer scope for probing and any separately approved commit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbePolicy {
    deployment: String,
    tenant: TenantId,
    recipient: NodeId,
    enrollment_revision: NonZeroU64,
    policy_revision: NonZeroU64,
    peer_registry_digest: ContentDigest,
    /// Further peers that each have to confirm a rotation on their own.
    #[serde(default)]
    additional: Vec<RequiredPeer>,
}

/// One further required peer with its independently reviewed revisions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequiredPeer {
    pub(super) recipient: NodeId,
    pub(super) enrollment_revision: NonZeroU64,
    pub(super) policy_revision: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u16,
    scope: RouteScope,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    journal_directory: PathBuf,
    exchange_directory: PathBuf,
    retained_checkpoint: Option<Digest>,
    #[serde(default)]
    provision: bool,
    #[serde(default)]
    reconcile: bool,
    #[serde(default)]
    active: Option<PublicationStorage>,
    #[serde(default)]
    candidate: Option<PublicationStorage>,
    offer_lifetime_ms: u64,
    #[serde(default)]
    commit: Option<CommitConfig>,
    operator: Option<operator::Plan>,
    /// The roles of `ProbePolicy::additional`, in the same order.
    #[serde(default)]
    recipients: Vec<Role>,
}

struct PinnedSettings {
    directory: PrivateDirectory,
    name: String,
    digest: Digest,
}

fn read_config(path: &Path) -> Result<(Config, PinnedSettings)> {
    let directory = PrivateDirectory::open(
        path.parent()
            .ok_or("invalid Agent Onion rollover configuration path")?,
    )?;
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("invalid Agent Onion rollover configuration name")?;
    let bytes = read_settings(&directory, name)?;
    let config =
        serde_json::from_slice(&bytes).map_err(|_| "invalid Agent Onion rollover configuration")?;
    Ok((
        config,
        PinnedSettings {
            directory,
            name: name.to_owned(),
            digest: digest(&bytes),
        },
    ))
}

impl ProbePolicy {
    pub(crate) fn matches_scope(&self, scope: &RouteScope, peer_registry: Digest) -> bool {
        *self.peer_registry_digest.as_bytes() == peer_registry
            && scope.deployment == self.deployment
            && scope.tenant == self.tenant.as_str()
            && scope.recipient_node == self.recipient.as_str()
            && scope.enrollment_revision == self.enrollment_revision.get()
            && scope.policy_revision == self.policy_revision.get()
    }

    /// Whether a rotation waits for this peer. Every other enrolled peer gets
    /// no offer and loses the old address at the cutover.
    pub(crate) fn requires(&self, node: &NodeId) -> bool {
        self.recipient == *node || self.additional.iter().any(|peer| peer.recipient == *node)
    }

    pub(crate) fn has_additional(&self) -> bool {
        !self.additional.is_empty()
    }

    pub(super) fn additional(&self) -> &[RequiredPeer] {
        &self.additional
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitConfig {
    candidate_generation: NonZeroU64,
    drain_ms: u64,
    /// The operator accepts in advance that the predecessor is retired at the
    /// signed deadline although the required confirmation is missing.
    #[serde(default)]
    retire_unconfirmed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationStorage {
    locator: String,
    state: PathBuf,
    cache: PathBuf,
    nickname: String,
}

impl PublicationStorage {
    fn open(self) -> Result<OnionServerConfig> {
        let expected = self
            .locator
            .parse::<OnionLocator>()
            .map_err(|_| "invalid Agent Onion storage locator")?;
        if expected.to_string() != self.locator {
            return Err("Agent Onion storage locator is noncanonical");
        }
        PrivateDirectory::open(&self.state)?;
        PrivateDirectory::open(&self.cache)?;
        let mut config = OnionServerConfig::new(self.state, self.cache);
        config.nickname = self.nickname;
        config.virtual_port = expected.port();
        config.expected_locator = Some(expected);
        if OnionServer::stored_identity(&config).ok().flatten() != config.expected_locator {
            return Err("Agent Onion storage key differs from the recorded locator");
        }
        Ok(config)
    }
}

fn select_storage(
    signed_active: &RouteVersion,
    active: Option<PublicationStorage>,
    candidate: Option<PublicationStorage>,
) -> Result<(Option<PublicationStorage>, Option<PublicationStorage>)> {
    if signed_active.generation == LocatorGeneration::FIRST.get() {
        if active.is_some() {
            return Err("Agent Onion genesis uses its enrolled identity storage");
        }
        return Ok((None, candidate));
    }
    if active
        .as_ref()
        .is_some_and(|storage| storage.locator == signed_active.locator)
    {
        return Ok((active, candidate));
    }
    if candidate
        .as_ref()
        .is_some_and(|storage| storage.locator == signed_active.locator)
    {
        return Ok((candidate, None));
    }
    Err("managed Agent Onion publication has no matching committed storage")
}

/// One additional required peer in the local status. The group owns its
/// journal, this handle only reads the recorded progress.
struct Watched {
    scope: RouteScope,
    joined_high_water: u64,
    journal: PrivateDirectory,
}

pub(crate) struct AgentProbeTrial {
    journal: Journal,
    /// Signs the private group decision of the primary recipient in advance.
    /// Only present together with additional recipients.
    signer: Option<LocatorSigner>,
    group: Group<Peer>,
    /// The peers of `group`, in the same order.
    peers: Vec<Watched>,
    /// The last failure of the local status, so that it is logged only once.
    status_failure: Option<&'static str>,
    identity: PrivateDirectory,
    anchor: Digest,
    exports: exports::Exports,
    settings: Arc<PinnedSettings>,
    active: Option<OnionServerConfig>,
    candidate: Option<OnionServerConfig>,
    offer_lifetime_ms: u64,
    commit: Option<CommitConfig>,
    operator: Option<Arc<operator::Operator>>,
    candidate_limits: AcceptLimits,
}

impl AgentProbeTrial {
    pub(crate) fn retained_active(identity: &Path) -> Result<Option<(Digest, Digest)>> {
        read_active(&PrivateDirectory::open(identity)?)
    }

    pub(crate) fn load(
        policy: Option<&ProbePolicy>,
        peer_registry: Digest,
        intake: &InternalProbeIntake,
        spec: &OnionServiceSpec,
        identity: &Path,
    ) -> Result<Option<Self>> {
        let path = std::env::var_os(CONFIG_ENV).map(PathBuf::from);
        Self::load_from(
            policy,
            peer_registry,
            intake,
            spec,
            identity,
            path.as_deref(),
        )
    }

    fn load_from(
        policy: Option<&ProbePolicy>,
        peer_registry: Digest,
        intake: &InternalProbeIntake,
        spec: &OnionServiceSpec,
        identity: &Path,
        path: Option<&Path>,
    ) -> Result<Option<Self>> {
        let identity = PrivateDirectory::open(identity)?;
        let retained_active = read_active(&identity)?;
        let Some(path) = path else {
            return if retained_active.is_some() {
                Err("managed Agent Onion publication requires its journal")
            } else {
                Ok(None)
            };
        };
        let policy = policy.ok_or("Agent Onion rollover requires its independent probe policy")?;
        if *policy.peer_registry_digest.as_bytes() != peer_registry {
            return Err("Agent Onion rollover policy differs from the installed peer registry");
        }
        let (config, settings) = read_config(path)?;
        if let Some(plan) = &config.operator {
            plan.separate_from(
                [
                    &spec.config.state_dir,
                    &spec.config.cache_dir,
                    &config.exchange_directory,
                ]
                .into_iter()
                .chain(config.active.iter().flat_map(|p| [&p.state, &p.cache])),
            )?;
        }
        let scope = config.scope;
        if config.version != VERSION
            || scope.plane != RolloverPlane::Internal
            || scope.service != spec.id.as_str()
            || scope.service == CLIENT_ONION_SERVICE
            || scope.node != intake.local_node_id().as_str()
            || scope.transport_fingerprint != intake.local_key_fingerprint()
            || !policy.matches_scope(&scope, peer_registry)
            || !intake.admits_peer_pin(&policy.recipient, scope.recipient_fingerprint)
            || !(1..=MAX_OFFER_LIFETIME_MS).contains(&config.offer_lifetime_ms)
            || (config.operator.is_some()
                && (config.candidate.is_some() || config.commit.is_some()))
            || config.commit.is_some_and(|commit| {
                config.candidate.is_none()
                    || commit.candidate_generation == NonZeroU64::MIN
                    || commit.drain_ms > MAX_OFFER_LIFETIME_MS
            })
        {
            return Err("Agent Onion rollover differs from its independent peer policy");
        }
        let genesis = RouteVersion {
            generation: spec.locator_generation.get(),
            locator: spec
                .config
                .expected_locator
                .as_ref()
                .ok_or("Agent Onion service has no recorded identity")?
                .to_string(),
        };
        if genesis.generation != LocatorGeneration::FIRST.get() {
            return Err("Agent Onion probe mode requires its enrolled genesis publication");
        }
        let public = crate::session_listener::decode_hex(&config.authority_public_key_hex)
            .ok_or("invalid Agent locator authority public pin")?;
        let anchor = genesis
            .anchor(&scope, digest(&public))
            .map_err(|_| "invalid Agent Onion rollover genesis")?;
        let floor = match config.retained_checkpoint {
            Some(floor) => floor,
            None if config.provision => checkpoint(anchor, anchor, anchor, 1, None),
            None => return Err("Agent Onion rollover requires an independent checkpoint"),
        };
        let reviewed = Reviewed::check(
            config.recipients,
            policy,
            intake,
            &Site {
                scope: &scope,
                genesis: &genesis,
                authority: &public,
                authority_directory: &config.authority_directory,
                journal_directory: &config.journal_directory,
                storage: [
                    &spec.config.state_dir,
                    &spec.config.cache_dir,
                    &config.exchange_directory,
                ]
                .into_iter()
                .chain(
                    [&config.active, &config.candidate]
                        .into_iter()
                        .flatten()
                        .flat_map(|storage| [&storage.state, &storage.cache]),
                )
                .collect(),
                plan: config.operator.as_ref(),
            },
        )?;
        let settings = Arc::new(settings);
        let signer = LocatorSigner::open_scoped(
            &config.authority_directory,
            scope,
            public.clone(),
            RolloverPlane::Internal,
            spec.id.as_str(),
        )?;
        let exchange = PrivateDirectory::open(&config.exchange_directory)?;
        let mut journal = Journal::open(
            &config.journal_directory,
            signer,
            genesis,
            floor,
            config.provision,
        )?;
        if config.reconcile {
            journal.reconcile()?;
        }
        let group = Group::open_internal(
            reviewed,
            &mut journal,
            Box::new(settings_current(Arc::clone(&settings))),
        )?;
        let peers = if group.is_empty() {
            Vec::new()
        } else {
            key_recovery::roster(journal.directory(), journal.anchor()?)?
                .ok_or("additional Internal recipient roster is absent")?
                .into_iter()
                .map(|peer| {
                    Ok(Watched {
                        journal: PrivateDirectory::open(&peer.journal_directory)?,
                        joined_high_water: peer.genesis_high_water,
                        scope: peer.scope,
                    })
                })
                .collect::<Result<Vec<_>>>()?
        };
        // The journal owns the custody lock of this authority since its open.
        let signer = if group.is_empty() {
            None
        } else {
            Some(LocatorSigner::open_scoped(
                &config.authority_directory,
                journal.scope().clone(),
                public,
                RolloverPlane::Internal,
                spec.id.as_str(),
            )?)
        };
        let view = journal.current()?;
        retention::refuse(journal.directory(), journal.anchor()?, &view.active)?;
        let operator = config
            .operator
            .map(|plan| {
                let additional = group.progress_for(Some(plan.generation))?;
                operator::Operator::open(plan, &journal, additional)
            })
            .transpose()?;
        let recovered = operator
            .as_ref()
            .map(|op| op.recovered(&view.active, spec.config.limits))
            .transpose()?
            .flatten();
        let (active, proposal) = if let Some(recovered) = recovered {
            (Some(recovered), None)
        } else {
            let (active, proposal) = select_storage(&view.active, config.active, config.candidate)?;
            (active.map(PublicationStorage::open).transpose()?, proposal)
        };
        let active_locator = locator(&view.active)?;
        let candidate = match proposal
            .map(|storage| {
                retention::refuse(
                    journal.directory(),
                    journal.anchor()?,
                    &RouteVersion {
                        generation: view.next_generation()?,
                        locator: storage.locator.clone(),
                    },
                )?;
                let candidate = storage.open()?;
                if candidate
                    .expected_locator
                    .as_ref()
                    .is_some_and(|next| next.host() == active_locator.host())
                {
                    return Err("Agent Onion candidate must have a distinct canonical identity");
                }
                Ok(candidate)
            })
            .transpose()
        {
            Ok(candidate) => candidate,
            Err(error) => {
                tracing::warn!(
                    error,
                    "Agent Onion rollover candidate storage was not enabled"
                );
                None
            }
        };
        let exports = exports::Exports::new(exchange, journal.scope().clone());
        let mut controller = Self {
            journal,
            signer,
            group,
            peers,
            status_failure: None,
            identity,
            anchor,
            exports,
            settings,
            active,
            candidate,
            offer_lifetime_ms: config.offer_lifetime_ms,
            commit: config.commit,
            operator,
            candidate_limits: spec.config.limits,
        };
        if retained_active.is_some() || config.commit.is_some() || view.active_handover().is_some()
        {
            controller.retain_publication(&view)?;
        }
        controller.track_recipients();
        Ok(Some(controller))
    }

    pub(crate) fn set_limits(&mut self, limits: AcceptLimits) {
        self.candidate_limits = limits;
        if let Some(candidate) = &mut self.candidate {
            candidate.limits = limits;
        }
    }

    pub(crate) fn has_candidate(&self) -> bool {
        self.candidate.is_some() || self.operator.as_ref().is_some_and(|op| op.has_candidate())
    }

    pub(crate) fn primary_spec(&self, genesis: &OnionServiceSpec) -> Result<OnionServiceSpec> {
        let view = self.journal.current()?;
        retention::refuse(
            self.journal.directory(),
            self.journal.anchor()?,
            &view.active,
        )?;
        if view.active.generation == LocatorGeneration::FIRST.get() {
            return Ok(genesis.clone());
        }
        let config = self
            .active
            .clone()
            .filter(|config| {
                locator(&view.active)
                    .is_ok_and(|active| config.expected_locator.as_ref() == Some(&active))
            })
            .ok_or("managed Agent Onion publication has no matching committed key")?;
        Ok(OnionServiceSpec {
            id: genesis.id.clone(),
            plane: OnionPlane::Internal,
            locator_generation: LocatorGeneration::new(view.active.generation)
                .map_err(|_| "invalid committed Agent publication generation")?,
            config,
        })
    }

    fn retain_publication(&self, view: &super::store::View) -> Result<()> {
        let active = view
            .active_handover()
            .and_then(|state| state.decision.as_ref())
            .map(|decision| decision.decision.commitment())
            .transpose()
            .map_err(|_| "invalid committed Agent publication")?
            .unwrap_or(self.anchor);
        self.identity.still_owned()?;
        if let Some((anchor, floor)) = read_active(&self.identity)? {
            if anchor != self.anchor
                || (floor != self.anchor
                    && !view.completed.iter().any(|state| {
                        state.decision.as_ref().is_some_and(|decision| {
                            matches!(decision.decision.kind, DecisionKind::Commit { .. })
                                && decision.decision.commitment().ok() == Some(floor)
                        })
                    }))
            {
                return Err("Agent Onion journal predates its last active publication");
            }
        }
        let mut bytes = [0; 64];
        bytes[..32].copy_from_slice(&self.anchor);
        bytes[32..].copy_from_slice(&active);
        match write_atomic_at_with_outcome(
            self.identity.dir.as_fd(),
            OsStr::new(ACTIVE_FILE),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => self.identity.still_owned(),
            _ => Err("Agent Onion publication record durability is unconfirmed"),
        }
    }

    pub(crate) fn launch(
        mut self,
        manager: OnionServiceManager,
        spec: OnionServiceSpec,
        intake: InternalProbeIntake,
        guard: impl Clone + Send + Sync + 'static,
        startup: crate::session_listener::InitialOnionDispatch,
    ) -> Result<AgentProbeRun> {
        let initial = self.journal.current()?;
        let recovered = initial
            .active_handover()
            .map(|state| {
                intake
                    .recover_rollover_candidate(
                        self.journal.scope(),
                        self.journal.public_key(),
                        self.journal.anchor()?,
                        state.offer.clone(),
                        state
                            .decision
                            .as_ref()
                            .ok_or("missing committed Agent decision")?,
                        self.policy_current()?,
                    )
                    .map_err(|_| "committed Agent probe could not be recovered")
            })
            .transpose()?;
        let (mut recovered_owner, recovered) = match recovered {
            Some((owner, route)) => {
                let route = self.group.recover_routes(
                    &intake,
                    route,
                    settings_current(Arc::clone(&self.settings)),
                )?;
                (Some(owner), Some(route))
            }
            None => (None, None),
        };
        let predecessor_intake = match recovered.as_ref() {
            Some(route) => intake
                .committed_rollover_intake(route)
                .map_err(|_| "committed Agent predecessor intake could not be recovered")?,
            None => intake.clone(),
        };
        let primary_intake = intake.clone();
        let primary_guard = guard.clone();
        let primary_startup = startup.clone();
        let primary = manager
            .start(
                &spec.id,
                |_| {},
                move |stream| {
                    let open = primary_startup.is_open();
                    let (intake, recovered, guard) = (
                        primary_intake.clone(),
                        recovered.clone(),
                        primary_guard.clone(),
                    );
                    async move {
                        if !open {
                            return;
                        }
                        let _guard = guard;
                        let _ = match recovered {
                            Some(route) => intake.serve_rollover_candidate(stream, route).await,
                            None => intake.serve_onion(stream, Duration::from_secs(8)).await,
                        };
                    }
                },
            )
            .map_err(|_| "Agent Onion primary could not reserve publication")?;
        let status = primary.status();
        // Follows the publisher that serves the active generation.
        let active: super::runtime::ActivePublisher =
            Arc::new(std::sync::RwLock::new(primary.status()));
        let active_status = active.clone();
        #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
        let genesis = self.journal.genesis().clone();
        let wait_for_pair = !startup.is_open();
        let (shutdown, mut stop) = watch::channel(false);
        let task = tokio::spawn(async move {
            if wait_for_pair {
                let ready = tokio::select! {
                    biased;
                    _ = stop.wait_for(|requested| *requested) => false,
                    _ = operator::interrupted(self.operator.as_deref(), false) => false,
                    ready = startup.wait() => ready,
                };
                if !ready {
                    if let Some(op) = &self.operator {
                        let _ = op.finish(&self.journal, true);
                    }
                    primary.stop_and_join().await;
                    return;
                }
            }
            let mut primary = Some(primary);
            let mut candidate = None;
            let mut candidate_owner = None;
            let mut candidate_active = false;
            for state in initial.completed.iter() {
                self.archive_decision(state);
            }
            self.archive_history(&initial.completed);
            self.report_exports();
            let operator = self.operator.clone();
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|requested| *requested) => Ok(()),
                _ = operator::interrupted(operator.as_deref(), true) => Err("local operator cancelled rollover"),
                result = self.probe(
                    &manager, &predecessor_intake, &guard, &mut primary, &mut recovered_owner, &mut candidate,
                    &mut candidate_owner, &mut candidate_active, &active_status,
                ) => result,
            };
            if let Err(error) = result {
                tracing::warn!(error, "Agent Onion rollover paused");
            }
            if let Err(error) = self.abort_pending() {
                tracing::warn!(error, "Agent Onion rollover abort could not be retained");
            }
            if !candidate_active {
                drop(candidate_owner.take());
                stop_candidate(&mut candidate).await;
            }
            let withdrawal = operator::interrupted(operator.as_deref(), false);
            tokio::pin!(withdrawal);
            let usable = operator.as_ref().is_none_or(|op| {
                op.finish(&self.journal, *stop.borrow()).is_ok() && op.emergency() == Ok(false)
            });
            if usable
                && self
                    .journal
                    .current()
                    .is_ok_and(|view| candidate_active || view.active == initial.active)
            {
                if let Some(owner) = candidate_owner.as_mut().or(recovered_owner.as_mut()) {
                    let mut retirement = operator::ResumedRetirement::new(
                        operator.as_deref(),
                        initial.active.generation,
                    );
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.wait_for(|requested| *requested) => break,
                            _ = &mut withdrawal => break,
                            () = retirement.tick() => {
                                if let Err(error) = retirement.advance(&self.journal) {
                                    tracing::warn!(error, "could not reconcile Agent Onion retirement");
                                    break;
                                }
                            }
                            () = self.exports.due() => self.retry_exports(),
                            (index, event) = self.group.next(false) => self.serve_member(index, event),
                            request = owner.next_confirmation() => {
                                let Some(request) = request else { break };
                                self.retain_confirmation(request);
                            }
                        }
                    }
                } else {
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.wait_for(|requested| *requested) => break,
                            _ = &mut withdrawal => break,
                            () = self.exports.due() => self.retry_exports(),
                            (index, event) = self.group.next(false) => self.serve_member(index, event),
                        }
                    }
                }
            }
            if let Some(op) = &operator
                && op.emergency() == Ok(true)
            {
                let _ = op.finish(&self.journal, true);
            }
            drop(candidate_owner);
            stop_candidate(&mut candidate).await;
            if let Some(primary) = primary {
                primary.stop_and_join().await;
            }
        });
        Ok(AgentProbeRun {
            shutdown,
            status,
            task: Some(task),
            #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
            active,
            #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
            genesis,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn probe(
        &mut self,
        manager: &OnionServiceManager,
        intake: &InternalProbeIntake,
        guard: &(impl Clone + Send + Sync + 'static),
        primary_owner: &mut Option<OnionSupervisor>,
        primary_control: &mut Option<InternalCandidateOwner>,
        candidate: &mut Option<OnionCandidatePublisher>,
        candidate_owner: &mut Option<InternalCandidateOwner>,
        candidate_active: &mut bool,
        active: &super::runtime::ActivePublisher,
    ) -> Result<()> {
        let view = self.journal.current()?;
        if view.pending.is_some() {
            // A restart lost the old process proof. The reservation is consumed.
            return Ok(());
        }
        let operator = self.operator.clone();
        if let Some(op) = &operator {
            if !op.has_candidate() {
                if let Some(state) = view.completed.last() {
                    self.exchange(state.clone())?;
                }
                return Ok(());
            }
        } else if self.candidate.is_none() {
            return match view.completed.last() {
                Some(state) => self.exchange(state.clone()),
                None => Ok(()),
            };
        }
        let (primary, offer, reservation, turn) = loop {
            if let Some(op) = &operator {
                self.drive_confirmations(op.wait_until_ready(), primary_control, candidate_owner)
                    .await??;
            }
            let turn = self
                .drive_confirmations(
                    manager.wait_candidate_turn(),
                    primary_control,
                    candidate_owner,
                )
                .await?
                .map_err(|_| "Agent Onion candidate turn is unavailable")?;
            let view = self.journal.current()?;
            let primary = primary_owner
                .as_ref()
                .ok_or("Agent Onion primary owner is unavailable")?
                .wait_published(PUBLICATION_BUDGET)
                .await
                .ok_or("Agent Onion primary did not publish")?;
            if !matches_publication(self.journal.scope(), &view.active, &primary) {
                return Err("recovered Agent Onion publication differs from its journal");
            }
            if let Some(state) = view.completed.last() {
                self.exchange(state.clone())?;
                self.report_exports();
            }
            if let Some(commit) = self.commit
                && commit.candidate_generation.get() != view.next_generation()?
            {
                return Err("Agent Onion commit approval differs from the next generation");
            }
            let view = self.journal.current()?;
            if let Some(op) = &operator {
                let Some(reservation) =
                    op.provision(manager, turn, &primary, &view, self.candidate_limits)?
                else {
                    continue;
                };
                let target = reservation
                    .spec()
                    .config
                    .expected_locator
                    .as_ref()
                    .ok_or("prepared Internal publisher lacks its exact locator")?;
                let offer =
                    self.journal
                        .reserve(view.revision, &primary, target, op.lifetime_ms())?;
                op.record(operator::Phase::Publishing, &self.journal.current()?)?;
                break (primary, offer, Some(reservation), None);
            } else {
                let target = self
                    .candidate
                    .as_ref()
                    .and_then(|cfg| cfg.expected_locator.as_ref())
                    .ok_or("missing Agent candidate locator")?;
                let offer = self.journal.reserve(
                    view.revision,
                    &primary,
                    target,
                    self.offer_lifetime_ms,
                )?;
                break (primary, offer, None, Some(turn));
            }
        };
        let (owner, route) = intake
            .authorize_rollover_candidate(
                self.journal.scope(),
                self.journal.public_key(),
                self.journal.anchor()?,
                offer.clone(),
                self.policy_current()?,
            )
            .map_err(|_| "Agent Onion rollover probe policy cannot be established")?;
        let route = self.group.prepare_routes(
            intake,
            route,
            &offer,
            &primary,
            settings_current(Arc::clone(&self.settings)),
        )?;
        self.track_recipients();
        let high_water = LocatorGeneration::new(offer.offer.prior_high_water)
            .map_err(|_| "invalid Agent Onion prior generation")?;
        *candidate_owner = Some(owner);
        let candidate_intake = intake.clone();
        let candidate_guard = (*guard).clone();
        let reachability = reachability::Reachability::new()?;
        let flight = reachability.clone();
        let handler = move |stream| {
            let (intake, route, guard, flight) = (
                candidate_intake.clone(),
                route.clone(),
                candidate_guard.clone(),
                flight.clone(),
            );
            async move {
                let _guard = guard;
                if let Some(stream) = flight.admit(stream).await {
                    let _ = intake.serve_rollover_candidate(stream, route).await;
                }
            }
        };
        let publisher = match reservation {
            Some(prepared) => prepared.start(|_| {}, handler),
            None => {
                let spec = OnionServiceSpec {
                    id: primary.service_id().clone(),
                    plane: OnionPlane::Internal,
                    locator_generation: LocatorGeneration::new(offer.offer.candidate.generation)
                        .map_err(|_| "invalid Agent candidate generation")?,
                    config: self
                        .candidate
                        .clone()
                        .ok_or("candidate storage unavailable")?,
                };
                manager.start_candidate_with_turn(
                    turn.ok_or("missing candidate slot")?,
                    &primary,
                    high_water,
                    spec,
                    |_| {},
                    handler,
                )
            }
        }
        .map_err(|_| "Agent Onion candidate cannot reserve the shared publisher slot")?;
        *candidate = Some(publisher);
        let publisher = candidate
            .as_ref()
            .ok_or("Agent Onion candidate owner is unavailable")?;
        let offer_end = offer.offer.expires_at_ms;
        let remaining = || now_ms().map(|now| Duration::from_millis(offer_end.saturating_sub(now)));
        let wait_publication = async {
            tokio::select! {
                biased;
                () = primary.retired() => Err("Agent Onion predecessor retired during publication"),
                publication = publisher.wait_published(PUBLICATION_BUDGET.min(remaining()?)) =>
                    publication.ok_or("Agent Onion candidate did not publish"),
            }
        };
        let publication = self
            .drive_confirmations(wait_publication, primary_control, candidate_owner)
            .await??;
        if !matches_publication(self.journal.scope(), &offer.offer.candidate, &publication) {
            return Err("Internal publisher does not match signed candidate");
        }
        if let Some(op) = &operator {
            op.record(operator::Phase::Proving, &self.journal.current()?)?;
        }
        let directory = self.journal.directory().duplicate()?;
        let verification = async {
            tokio::select! {
                biased;
                () = primary.retired() => Err("Agent predecessor retired during verification"),
                result = reachability.verify(&directory, &publication, remaining()?) => result,
            }
        };
        self.drive_confirmations(verification, primary_control, candidate_owner)
            .await??;
        if !reachability.is_verified() || !offer.offer.is_live(now_ms()?) {
            return Err("Agent publication proof is stale");
        }
        let consent = if let Some(op) = &operator {
            let review = async {
                tokio::select! {
                    biased;
                    () = primary.retired() => Err("Agent predecessor retired before offer"),
                    () = publication.retired() => Err("Agent candidate retired before offer"),
                    result = op.offer(&offer) => result,
                }
            };
            Some(
                self.drive_confirmations(review, primary_control, candidate_owner)
                    .await??,
            )
        } else {
            None
        };
        if !reachability.is_verified()
            || !offer.offer.is_live(now_ms()?)
            || !publication.is_live()
            || !primary.is_live()
        {
            return Err("Agent publication proof is stale");
        }
        let mut revision = self.journal.current()?.revision;
        self.exchange(HandoverState {
            offer: offer.clone(),
            decision: None,
            progress: HandoverProgress {
                required: 1,
                staged: 0,
                committed: 0,
            },
        })?;
        self.group.offer()?;
        drop(consent);
        // Reported only now, without holding the operator's consent lease.
        self.report_exports();
        let expires = tokio::time::sleep(remaining()?);
        tokio::pin!(expires);
        let owner = candidate_owner
            .as_mut()
            .ok_or("Agent Onion probe owner is unavailable")?;
        let commitment = offer
            .offer
            .commitment()
            .map_err(|_| "invalid Agent locator offer")?;
        // Without a possible decision every stage is answered at once.
        let holding = operator.is_some() || self.commit.is_some();
        let mut stage_until = None;
        let mut accept_primary_confirmations = primary_control.is_some();
        let mut staged = None;
        // A supervised recipient closes the authenticated channel after
        // receiving the stage reply. Retain the actual request until the
        // local decision, so late consent cannot depend on a dead link.
        let mut pending_reply = None;
        let decision = loop {
            tokio::select! {
                () = primary.retired() => return Err("Agent Onion predecessor retired"),
                () = publication.retired() => return Err("Agent Onion candidate retired"),
                () = &mut expires => return Ok(()),
                request = next_confirmation(primary_control), if accept_primary_confirmations => {
                    if let Some(request) = request {
                        self.retain_confirmation(request);
                        revision = self.journal.current()?.revision;
                    } else {
                        accept_primary_confirmations = false;
                    }
                }
                () = tokio::time::sleep(operator::TICK),
                    if staged.is_some() && operator.is_some() || holding && !self.group.is_empty() => {}
                (index, event) = self.group.next(true) => match event {
                    Event::Stage(request) => {
                        if self.group.stage(index, request, &publication, holding)? {
                            self.track_recipients();
                        }
                    }
                    event => self.serve_member(index, event),
                },
                request = owner.next_stage() => {
                    let Some(request) = request else {
                        return Err("Agent Onion staging receiver closed");
                    };
                    match self.journal.resolve_internal_stage(revision, &publication, &request) {
                        Ok(retained) if retained != revision => {
                            revision = retained;
                            staged = request.observation();
                            // Keep the live request until an already authorized
                            // commit has rechecked its exact channel witness.
                            pending_reply = Some(request);
                            let view = self.journal.current()?;
                            stage_until = view.stage_until_ms;
                            if let Some(op) = &operator {
                                op.record(operator::Phase::Staged, &view)?;
                            }
                            self.exchange(HandoverState {
                                offer: offer.clone(),
                                decision: None,
                                progress: HandoverProgress { required: 1, staged: 1, committed: 0 },
                            })?;
                            self.track_recipients();
                        }
                        Ok(_) => match staged.as_mut() {
                            Some(stage) if holding && !self.group.is_empty() => {
                                renew(stage, &mut pending_reply, request, commitment, &publication);
                            }
                            _ => request.finish(true),
                        },
                        Err(error) => {
                            request.finish(false);
                            tracing::warn!(error, "Agent Onion stage receipt could not be retained");
                        }
                    }
                }
            }
            let quorum = !holding || self.group.is_empty() || self.group.ready(&publication)?;
            let Some(observation) = staged.as_ref() else {
                continue;
            };
            if holding && !self.group.is_empty() {
                let now = now_ms()?;
                if stage_until.is_none_or(|until| now > until) {
                    return Err("Agent stage expired while waiting for every required recipient");
                }
                // A peer whose channel closed meanwhile repeats its stage as
                // a lookup. The decision waits until all of them are live.
                if !quorum
                    || !is_held(
                        Some(observation),
                        pending_reply.as_ref(),
                        commitment,
                        &publication,
                    )
                {
                    continue;
                }
            }
            let (drain_ms, review) = match &operator {
                Some(op) => {
                    if self.group.is_empty()
                        && pending_reply
                            .as_ref()
                            .and_then(|request| request.observation())
                            .is_none()
                    {
                        return Err("supervised Agent stage channel closed before consent");
                    }
                    let Some(approval) = op.commit_gate()? else {
                        continue;
                    };
                    (op.drain_ms(), Some(approval))
                }
                None => {
                    let Some(commit) = self.commit else {
                        if let Some(request) = pending_reply.take() {
                            request.finish(true);
                        }
                        continue;
                    };
                    (commit.drain_ms, None)
                }
            };
            let decision = self.group.commit_internal(
                &mut self.journal,
                self.signer.as_ref(),
                revision,
                &primary,
                &publication,
                observation,
                drain_ms,
                || intake.retire_publication(),
            )?;
            if let Some(request) = pending_reply.take() {
                request.finish(true);
            }
            self.group.answer();
            reachability.committed(&publication)?;
            if let Some(review) = review {
                review.committed(&self.journal.current()?)?;
            }
            self.track_recipients();
            break decision;
        };
        let committed = self.journal.current()?;
        self.retain_publication(&committed)?;
        self.group.activate(&publication)?;
        owner
            .activate(&publication, &decision)
            .map_err(|_| "Agent Onion committed candidate could not be activated")?;
        *candidate_active = true;
        // Before the predecessor stops, so that a reader never sees a gap.
        *active
            .write()
            .map_err(|_| "Agent Onion publication status is unavailable")? = publisher.status();
        if let Some(state) = committed.active_handover() {
            self.archive_decision(state);
            self.archive_history(&committed.completed);
            if let Err(error) = self.exchange(state.clone()) {
                tracing::warn!(error, "Agent Onion durable commit could not be exported");
            }
            if let Err(error) = self.group.publish_decided() {
                tracing::warn!(
                    error,
                    "required Agent handovers could not be read for their export"
                );
            }
            self.report_exports();
        }
        tracing::info!(checkpoint = %blake3::Hash::from_bytes(committed.checkpoint), "Agent Onion cutover retained");
        let DecisionKind::Commit { drain_until_ms } = decision.decision.kind else {
            return Err("Agent Onion cutover has no signed drain deadline");
        };
        let drain = tokio::time::sleep(Duration::from_millis(
            drain_until_ms.saturating_sub(now_ms()?),
        ));
        self.drive_confirmations(drain, primary_control, candidate_owner)
            .await?;
        if let Some(op) = &operator {
            loop {
                self.track_recipients();
                if op.may_retire(&self.journal.current()?)? {
                    break;
                }
                self.drive_confirmations(
                    tokio::time::sleep(operator::TICK),
                    primary_control,
                    candidate_owner,
                )
                .await?;
            }
        } else if !self.confirmations_complete()? {
            if self.commit.is_some_and(|commit| commit.retire_unconfirmed) {
                tracing::warn!(
                    "retiring the Agent Onion predecessor without the required confirmation by explicit configuration"
                );
            } else {
                // Application admission ended at commit. Only the publisher
                // teardown and the promotion wait. The recipient may need a
                // pending export to confirm, so failed writes are retried
                // while the hold drives the confirmations.
                tracing::warn!(
                    pending_exports = %self.pending_exports(),
                    "holding the Agent Onion predecessor because the required confirmation is missing"
                );
                while !self.confirmations_complete()? {
                    self.drive_confirmations(
                        tokio::time::sleep(operator::TICK),
                        primary_control,
                        candidate_owner,
                    )
                    .await?;
                }
            }
        }
        if let Some(old) = primary_owner.as_mut() {
            let result = self
                .drive_confirmations(old.stop_and_confirm(), primary_control, candidate_owner)
                .await?
                .map_err(|_| "Agent Onion predecessor teardown could not be confirmed");
            primary_owner.take();
            result?;
        }
        self.drive_confirmations(
            promote_committed_publisher(publisher),
            primary_control,
            candidate_owner,
        )
        .await??;
        if let Some(op) = &operator {
            op.record(operator::Phase::Retired, &self.journal.current()?)?;
        }
        Ok(())
    }

    fn handover_progress(&self) -> Result<Option<HandoverProgress>> {
        let view = self.journal.current()?;
        Ok(view.active_handover().map(|state| state.progress))
    }

    /// Whether the primary and every additional recipient that took part in
    /// the active Commit have confirmed it.
    fn confirmations_complete(&self) -> Result<bool> {
        let additional = self.group.progress()?;
        Ok(confirmation_complete(self.handover_progress()?) && additional.0 == additional.2)
    }

    /// Keep the operator's counts and rows of the recipients current. A stale
    /// count can only delay the retirement of the predecessor. This takes the
    /// mailbox lock, so no caller may hold a lease of the operator.
    fn track_recipients(&mut self) {
        let failure = self.report_recipients().err();
        if let Some(error) = failure
            && self.status_failure != failure
        {
            tracing::warn!(
                error,
                "required Agent recipient status could not be retained"
            );
        }
        self.status_failure = failure;
    }

    fn report_recipients(&self) -> Result<()> {
        let Some(op) = &self.operator else {
            return Ok(());
        };
        let generation = op.generation();
        let rows = self
            .group
            .progress_for(Some(generation))
            .and_then(|additional| {
                if !self.group.is_empty() {
                    op.recipients(additional)?;
                }
                self.recipient_rows(generation, additional)
            });
        let scopes = std::iter::once(self.journal.scope())
            .chain(self.peers.iter().map(|peer| &peer.scope))
            .collect::<Vec<_>>();
        // A failure above leaves the rows unknown instead of outdated.
        let known = rows.as_ref().ok().and_then(|rows| rows.as_deref());
        let reported = op.report_peers(&scopes, known);
        rows.and(reported)
    }

    /// The primary first, then every peer that takes part in `generation`. The
    /// rows of the peers are unverified, so they only count while their sums
    /// equal the verified `additional` ones. Otherwise all rows are unknown.
    fn recipient_rows(
        &self,
        generation: u64,
        additional: (u16, u16, u16),
    ) -> Result<Option<Vec<RecipientProgress>>> {
        let view = self.journal.current()?;
        let (staged, committed) = match view.active_handover() {
            Some(state) if state.offer.offer.candidate.generation == generation => (
                state.progress.staged == state.progress.required,
                state.progress.committed == state.progress.required,
            ),
            _ => {
                let offered = view
                    .pending
                    .as_ref()
                    .is_some_and(|offer| offer.offer.candidate.generation == generation);
                (offered && view.staged, false)
            }
        };
        let row = |scope: &RouteScope, staged, committed| RecipientProgress {
            scope: scope.clone(),
            staged,
            committed,
            observed: RecipientObservation::default(),
        };
        let mut rows = vec![row(self.journal.scope(), staged, committed)];
        let mut counted = (0, 0, 0);
        for peer in &self.peers {
            // A peer enrolled on this route has no part in its handover.
            if generation <= peer.joined_high_water {
                continue;
            }
            let Ok((staged, committed)) =
                super::store::recorded_progress(&peer.journal, generation)
            else {
                return Ok(None);
            };
            counted.0 += 1;
            counted.1 += u16::from(staged);
            counted.2 += u16::from(committed);
            rows.push(row(&peer.scope, staged, committed));
        }
        Ok((counted == additional).then_some(rows))
    }

    fn serve_member(&mut self, index: usize, event: Event) {
        self.group.serve(index, event);
        self.track_recipients();
        self.report_exports();
    }

    /// Serve receipts and retry failed exports until the operation resolves.
    /// Neither one can complete the operation itself.
    async fn drive_confirmations<T>(
        &mut self,
        operation: impl Future<Output = T>,
        primary: &mut Option<InternalCandidateOwner>,
        candidate: &mut Option<InternalCandidateOwner>,
    ) -> Result<T> {
        let mut accept_primary = primary.is_some();
        let mut accept_candidate = candidate.is_some();
        tokio::pin!(operation);
        loop {
            tokio::select! {
                output = &mut operation => return Ok(output),
                () = self.exports.due() => self.retry_exports(),
                (index, event) = self.group.next(false) => self.serve_member(index, event),
                request = next_confirmation(primary), if accept_primary => {
                    if let Some(request) = request {
                        self.retain_confirmation(request);
                        self.journal.current()?;
                    } else {
                        accept_primary = false;
                    }
                }
                request = next_confirmation(candidate), if accept_candidate => {
                    if let Some(request) = request {
                        self.retain_confirmation(request);
                        self.journal.current()?;
                    } else {
                        accept_candidate = false;
                    }
                }
            }
        }
    }

    fn retain_confirmation(&mut self, request: InternalCommitRequest) {
        let Some(result) = retain_receipt(&mut self.journal, request) else {
            return;
        };
        let ack = match result {
            Ok(ack) => ack,
            Err(error) => {
                tracing::warn!(
                    error,
                    "Agent Onion commit confirmation could not be retained"
                );
                return;
            }
        };
        let result = self.journal.current().and_then(|view| {
            if let Some(op) = &self.operator {
                op.update(&view)?;
            }
            if view.pending.is_none()
                && let Some(state) = view.completed.last()
                && state.offer.offer.commitment().ok() == Some(ack.offer_digest)
            {
                self.exchange(state.clone())?;
            }
            Ok(())
        });
        if let Err(error) = result {
            tracing::warn!(
                error,
                "Agent Onion durable confirmation could not be exported"
            );
        }
        self.track_recipients();
        // This write may also have settled the last pending export.
        self.report_exports();
    }

    fn policy_current(&self) -> Result<impl Fn() -> bool + Send + Sync + 'static> {
        self.settings.directory.still_owned()?;
        Ok(settings_current(Arc::clone(&self.settings)))
    }

    /// Close the undecided reservation of every recipient. The additional ones
    /// may still have to follow a primary that is already decided.
    fn abort_pending(&mut self) -> Result<()> {
        let primary = self.abort_primary();
        if self.group.is_empty() {
            self.track_recipients();
            return primary;
        }
        let additional = self.group.settle(&mut self.journal);
        self.track_recipients();
        self.report_exports();
        primary.and(additional)
    }

    fn abort_primary(&mut self) -> Result<()> {
        let view = self.journal.current()?;
        if view.pending.is_none() {
            return Ok(());
        }
        self.journal.abort(view.revision)?;
        let closed = self.journal.current()?;
        let state = closed
            .completed
            .last()
            .ok_or("Agent Onion durable abort is unavailable")?;
        tracing::info!(checkpoint = %blake3::Hash::from_bytes(closed.checkpoint), "Agent Onion probe reservation closed");
        self.archive_decision(state);
        self.archive_history(&closed.completed);
        let result = self.exchange(state.clone());
        self.report_exports();
        result
    }

    fn exchange(&mut self, state: HandoverState) -> Result<()> {
        self.exports.latest(&state)
    }

    fn archive_decision(&mut self, state: &HandoverState) {
        if let Err(error) = self.exports.decision(state) {
            tracing::warn!(error, "Agent Onion decided handover could not be exported");
        }
    }

    fn archive_history(&mut self, completed: &[HandoverState]) {
        if let Err(error) = self.exports.history(completed) {
            tracing::warn!(
                error,
                "Agent Onion signed recovery chain could not be exported"
            );
        }
    }

    /// Repeat failed writes from the verified journal. The journal itself is
    /// only read, so a retry can neither commit nor confirm anything.
    fn retry_exports(&mut self) {
        match self.journal.current() {
            Ok(view) => self.exports.retry(&view.completed, view.pending.is_some()),
            Err(_) => self.exports.defer(),
        }
        self.report_exports();
    }

    fn pending_exports(&self) -> String {
        self.group
            .pending_exports(self.exports.pending().to_string())
    }

    /// Show each change of the pending exports once, not every attempt.
    fn report_exports(&mut self) {
        if self.exports.take_change() | self.group.take_export_change() {
            tracing::info!(
                pending_exports = %self.pending_exports(),
                "Agent Onion handover export status changed"
            );
        }
        // Outside the change check, so that a failed mailbox write is tried
        // again at the next report. No caller holds the operator lease.
        if let Some(operator) = &self.operator {
            let pending = self.pending_exports();
            if let Err(error) = operator.exports((pending != "none").then_some(pending)) {
                tracing::warn!(error, "Agent Onion export status could not be retained");
            }
        }
    }
}

/// Whether the controller settings are still those this start has reviewed.
fn settings_current(
    settings: Arc<PinnedSettings>,
) -> impl Fn() -> bool + Clone + Send + Sync + 'static {
    move || {
        settings.directory.still_owned().is_ok()
            && read_settings(&settings.directory, &settings.name)
                .is_ok_and(|bytes| digest(&bytes) == settings.digest)
    }
}

/// Retain one commit receipt and answer its sender. A lookup only reads the
/// journal and returns `None`.
pub(super) fn retain_receipt(
    journal: &mut Journal,
    request: InternalCommitRequest,
) -> Option<Result<CommittedAck>> {
    if request.is_lookup() {
        let result = (|| {
            let expected = request.acknowledgement().ok_or(())?;
            let id = expected.commitment().map_err(|_| ())?;
            match journal.read_confirmation(id).map_err(|_| ())? {
                Some(recorded) if &recorded == expected => Ok(true),
                Some(_) => Err(()),
                None => Ok(false),
            }
        })();
        request.finish_lookup(result);
        return None;
    }
    let result = journal.confirm_internal_committed(&request);
    request.finish(result.is_ok());
    Some(result)
}

/// A missing active handover is unknown, never confirmed.
fn confirmation_complete(progress: Option<HandoverProgress>) -> bool {
    progress.is_some_and(|progress| progress.committed == progress.required)
}

fn write_decided_exchange(
    directory: &PrivateDirectory,
    scope: &RouteScope,
    state: &HandoverState,
) -> Result<()> {
    let offer = &state.offer.offer;
    let decision = state
        .decision
        .as_ref()
        .ok_or("Agent Onion handover is undecided")?;
    if &offer.scope != scope || decision.decision.candidate_generation != offer.candidate.generation
    {
        return Err("Agent Onion handover differs from the enrolled recovery scope");
    }
    let scope = scope
        .commitment()
        .map_err(|_| "invalid Agent Onion handover scope")?;
    let name = format!(
        "agent-onion-rollover-v1-{}-{}.json",
        blake3::Hash::from_bytes(scope),
        offer.candidate.generation,
    );
    write_exchange(directory, &name, state)
}

fn write_exchange(directory: &PrivateDirectory, name: &str, state: &HandoverState) -> Result<()> {
    directory.still_owned()?;
    let bytes = serde_json::to_vec(state).map_err(|_| "Agent Onion handover cannot be encoded")?;
    if bytes.len() > MAX_ROLLOVER_STATE {
        return Err("Agent Onion handover exceeds its bounds");
    }
    match write_atomic_at_with_outcome(
        directory.dir.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) => Ok(()),
        _ => Err("Agent Onion handover exchange durability is unconfirmed"),
    }
}

pub(crate) struct AgentProbeRun {
    shutdown: watch::Sender<bool>,
    status: crate::session_listener::OnionPublicationStatus,
    task: Option<JoinHandle<()>>,
    #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
    active: super::runtime::ActivePublisher,
    #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
    genesis: RouteVersion,
}

impl AgentProbeRun {
    #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
    pub(crate) fn embedded_publication(&self) -> crate::session_serve_remote::EmbeddedPublication {
        crate::session_serve_remote::EmbeddedPublication {
            status: self.status.clone(),
            managed: Some((
                self.genesis.clone(),
                super::runtime::embedded_source(&self.active, &self.shutdown),
            )),
        }
    }

    pub(crate) fn initial_status(&self) -> crate::session_listener::OnionPublicationStatus {
        self.status.clone()
    }

    pub(crate) async fn stop_and_join(mut self) {
        self.shutdown.send_replace(true);
        if let Some(task) = self.task.as_mut()
            && task.await.is_err()
        {
            tracing::warn!("Agent Onion probe shutdown could not be confirmed");
        }
        self.task.take();
    }
}

impl Drop for AgentProbeRun {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

fn read_settings(directory: &PrivateDirectory, name: &str) -> Result<Vec<u8>> {
    let file = directory
        .file(name)?
        .ok_or("Agent Onion rollover configuration is absent")?;
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Agent Onion rollover configuration is unavailable")?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err("Agent Onion rollover configuration is oversized");
    }
    Ok(bytes)
}

fn read_active(directory: &PrivateDirectory) -> Result<Option<(Digest, Digest)>> {
    let Some(file) = directory.file(ACTIVE_FILE)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(65)
        .read_to_end(&mut bytes)
        .map_err(|_| "Agent Onion active publication record is unavailable")?;
    let bytes: [u8; 64] = bytes
        .try_into()
        .map_err(|_| "invalid Agent Onion active publication record")?;
    let (anchor, active) = bytes.split_at(32);
    Ok(Some((
        anchor
            .try_into()
            .map_err(|_| "invalid Agent Onion genesis anchor")?,
        active
            .try_into()
            .map_err(|_| "invalid Agent Onion active record")?,
    )))
}

async fn stop_candidate(candidate: &mut Option<OnionCandidatePublisher>) {
    if let Some(publisher) = candidate.as_mut() {
        if let Err(error) = publisher.stop_and_confirm().await {
            tracing::warn!(%error, "Agent Onion candidate teardown could not be confirmed");
        }
        candidate.take();
    }
}

async fn next_confirmation(
    owner: &mut Option<InternalCandidateOwner>,
) -> Option<InternalCommitRequest> {
    match owner {
        Some(owner) => owner.next_confirmation().await,
        None => pending().await,
    }
}

#[cfg(test)]
mod live;

#[cfg(test)]
mod tests {
    use super::*;

    const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const C: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";

    fn storage(locator: &str) -> PublicationStorage {
        PublicationStorage {
            locator: locator.to_owned(),
            state: PathBuf::from("state"),
            cache: PathBuf::from("cache"),
            nickname: "test".to_owned(),
        }
    }

    #[test]
    fn separate_storage_keeps_commit_bootable_before_operator_edits_config() -> Result<()> {
        let previous = RouteVersion {
            generation: 2,
            locator: B.to_owned(),
        };
        let committed = RouteVersion {
            generation: 3,
            locator: C.to_owned(),
        };
        let (active, next) = select_storage(&previous, Some(storage(B)), Some(storage(C)))?;
        assert_eq!(active.map(|selected| selected.locator).as_deref(), Some(B));
        assert_eq!(next.map(|selected| selected.locator).as_deref(), Some(C));

        let (active, next) = select_storage(&committed, Some(storage(B)), Some(storage(C)))?;
        assert_eq!(active.map(|selected| selected.locator).as_deref(), Some(C));
        assert!(next.is_none());
        assert!(select_storage(&committed, Some(storage(B)), None).is_err());
        assert!(select_storage(&committed, None, Some(storage(C))).is_ok());
        Ok(())
    }

    #[test]
    fn additional_recipients_are_optional_controller_settings() -> serde_json::Result<()> {
        let scope = serde_json::json!({
            "deployment": "deployment", "service": "internal-service", "plane": "internal",
            "node": "owner", "transport_fingerprint": vec![1; 32], "tenant": "tenant",
            "recipient_node": "agent", "recipient_fingerprint": vec![2; 32],
            "enrollment_revision": 3, "policy_revision": 4,
            "authority_id": "authority", "authority_version": 1,
        });
        let mut raw = serde_json::json!({
            "version": 1, "scope": scope, "authority_public_key_hex": "00",
            "authority_directory": "/authority", "journal_directory": "/journal",
            "exchange_directory": "/exchange", "offer_lifetime_ms": 1,
        });
        assert!(
            serde_json::from_value::<Config>(raw.clone())?
                .recipients
                .is_empty()
        );
        raw["recipients"] = serde_json::json!([{
            "scope": scope, "recipient_public_key_hex": "01", "authority_public_key_hex": "02",
            "authority_directory": "/authority-2", "journal_directory": "/journal-2",
            "exchange_directory": "/exchange-2",
        }]);
        assert_eq!(
            serde_json::from_value::<Config>(raw.clone())?
                .recipients
                .len(),
            1
        );
        raw["recipients"][0]["optional"] = true.into();
        assert!(serde_json::from_value::<Config>(raw).is_err());
        Ok(())
    }

    #[test]
    fn retirement_needs_the_required_confirmation() {
        let progress = |committed| {
            Some(HandoverProgress {
                required: 1,
                staged: 1,
                committed,
            })
        };
        assert!(!confirmation_complete(None));
        assert!(!confirmation_complete(progress(0)));
        assert!(confirmation_complete(progress(1)));
    }

    #[test]
    fn unconfirmed_retirement_is_an_explicit_choice() -> serde_json::Result<()> {
        let mut raw = serde_json::json!({"candidate_generation": 2, "drain_ms": 1});
        assert!(!serde_json::from_value::<CommitConfig>(raw.clone())?.retire_unconfirmed);
        raw["retire_unconfirmed"] = true.into();
        assert!(serde_json::from_value::<CommitConfig>(raw.clone())?.retire_unconfirmed);
        raw["retire_unconfirmed_after_ms"] = true.into();
        assert!(serde_json::from_value::<CommitConfig>(raw).is_err());
        Ok(())
    }

    #[test]
    fn next_offer_keeps_the_exact_decided_handover_available()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let parent = tempfile::tempdir()?;
        let exchange = PrivateDirectory::open(parent.path())?;
        let scope = RouteScope {
            deployment: "deployment".into(),
            service: "internal-service".into(),
            plane: RolloverPlane::Internal,
            node: "owner".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: "agent".into(),
            recipient_fingerprint: [2; 32],
            enrollment_revision: 3,
            policy_revision: 4,
            authority_id: "authority".into(),
            authority_version: 1,
        };
        let mut offer = RouteOffer {
            version: VERSION,
            scope: scope.clone(),
            prior: RouteVersion {
                generation: 1,
                locator: B.into(),
            },
            prior_high_water: 1,
            prior_record: [3; 32],
            prior_lineage: [3; 32],
            candidate: RouteVersion {
                generation: 2,
                locator: C.into(),
            },
            rotation_id: [4; 16],
            probe_nonce: [5; 32],
            not_before_ms: 100,
            expires_at_ms: 200,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment()?,
            rotation_id: offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: 210,
            decision_epoch: 1,
            kind: DecisionKind::Abort,
        };
        let abort = HandoverState {
            offer: SignedOffer {
                offer: offer.clone(),
                signature: vec![6; ML_DSA_87_SIGNATURE_BYTES],
            },
            decision: Some(SignedDecision {
                decision: decision.clone(),
                signature: vec![7; ML_DSA_87_SIGNATURE_BYTES],
            }),
            progress: HandoverProgress {
                required: 1,
                staged: 0,
                committed: 0,
            },
        };
        write_decided_exchange(&exchange, &scope, &abort)?;
        write_exchange(&exchange, OFFER_FILE, &abort)?;
        super::super::recovery_export::write_bundle(
            &exchange,
            "agent-recovery.json",
            &scope,
            std::slice::from_ref(&abort),
        )?;
        let bundle: serde_json::Value =
            serde_json::from_slice(&std::fs::read(parent.path().join("agent-recovery.json"))?)?;
        assert_eq!(
            bundle["transitions"],
            serde_json::json!([{"offer": &abort.offer, "decision": &abort.decision}])
        );
        offer.prior_lineage = decision.commitment()?;
        offer.prior_high_water = 2;
        offer.rotation_id = [8; 16];
        offer.probe_nonce = [9; 32];
        offer.not_before_ms = 250;
        offer.expires_at_ms = 350;
        offer.candidate = RouteVersion {
            generation: 3,
            locator: "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443".into(),
        };
        let pending = HandoverState {
            offer: SignedOffer {
                offer,
                signature: vec![8; ML_DSA_87_SIGNATURE_BYTES],
            },
            decision: None,
            progress: abort.progress,
        };
        assert!(write_decided_exchange(&exchange, &scope, &pending).is_err());
        write_exchange(&exchange, OFFER_FILE, &pending)?;

        let name = format!(
            "agent-onion-rollover-v1-{}-2.json",
            blake3::Hash::from_bytes(scope.commitment()?)
        );
        let retained = HandoverState::from_wire(&std::fs::read(parent.path().join(name))?)?;
        let latest = HandoverState::from_wire(&std::fs::read(parent.path().join(OFFER_FILE))?)?;
        assert!(retained.offer == abort.offer && retained.decision == abort.decision);
        assert!(latest.decision.is_none() && latest.offer == pending.offer);
        Ok(())
    }
}
