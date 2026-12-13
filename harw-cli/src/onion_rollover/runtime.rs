use std::sync::Arc;
use std::time::Duration;

use harw_node_listener::{
    StreamIntake,
    rollover::{
        CommitReceiptAction, CommitReceiptRequest, CommittedRoutes, RolloverAdmission,
        RolloverAdmissionOwner, RolloverProbeOwner, RolloverProbeRoute,
    },
};
use harw_node_transport::{NodeIdentity, NodeVerifier, node_key_fingerprint};
use harw_onion::{
    AcceptLimits, OnionCandidatePublisher, OnionServer, OnionServerConfig, OnionServiceId,
    OnionServiceManager, OnionServiceSpec, OnionSupervisor,
};
use harw_protocol::onion_rollover::{HandoverProgress, HandoverState};
use harw_types::NodeId;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use crate::onion_identity::publication_fence::ClientPublicationFence;
use super::{
    recovery_export::RecoveryExport,
    store::{View, checkpoint},
    *,
};

// Keep the live fixture inside the controller's privacy boundary. Its
// barrier needs the same journal, receipt handler and physical inlet.
#[cfg(test)]
#[path = "../personal_uia_cycle/launch/signed_routes.rs"]
pub(crate) mod signed_routes;

pub(super) const CONFIG_ENV: &str = "HARW_ONION_ROLLOVER_CONFIG";
const CONFIG_LIMIT: u64 = 128 * 1024;
const CLIENT_PUBLICATION_CAPACITY: usize = 20;
const HANDSHAKE_BUDGET: Duration = Duration::from_secs(30);
const PUBLICATION_BUDGET: Duration = Duration::from_secs(600);
const RECOVERY_EXPORT_RETRY: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u16,
    scope: RouteScope,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    journal_directory: PathBuf,
    genesis: RouteVersion,
    retained_checkpoint: Option<Digest>,
    recovery_directory: Option<PathBuf>,
    #[serde(default)]
    provision: bool,
    #[serde(default)]
    reconcile: bool,
    publications: Vec<PublicationStorage>,
    proposal: Option<Proposal>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationStorage {
    locator: String,
    state: PathBuf,
    cache: PathBuf,
    nickname: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    locator: String,
    offer_lifetime_ms: u64,
    drain_ms: u64,
    /// Operator opt-in to a signed cutover once the exact enrolled member
    /// has proved this candidate. Without it this run remains probe-only.
    commit_on_staged: bool,
}

pub(crate) struct ConfiguredRollover {
    journal: Journal,
    publications: Vec<PublicationStorage>,
    proposal: Option<Proposal>,
    client_limits: AcceptLimits,
    recovery_export: Option<RecoveryExport>,
    recovery_export_pending: bool,
}

impl ConfiguredRollover {
    /// Only the explicit local operator configuration can enable this lane.
    pub(crate) fn load(
        identity: &NodeIdentity,
        verifier: &dyn NodeVerifier,
    ) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os(CONFIG_ENV).map(PathBuf::from) else {
            return Ok(None);
        };
        let dir = PrivateDirectory::open(
            path.parent()
                .ok_or("rollover configuration path is invalid")?,
        )?;
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or("rollover configuration path is invalid")?;
        let file = dir.file(name)?.ok_or("rollover configuration is missing")?;
        let mut bytes = Vec::new();
        file.take(CONFIG_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "rollover configuration is unavailable")?;
        if bytes.len() as u64 > CONFIG_LIMIT {
            return Err("rollover configuration is oversized");
        }
        let config: Config =
            serde_json::from_slice(&bytes).map_err(|_| "rollover configuration is invalid")?;
        if config.version != VERSION
            || config.scope.node != identity.node_id.as_str()
            || node_key_fingerprint(&identity.public_key)
                != Some(config.scope.transport_fingerprint)
            || config.publications.is_empty()
            || config.publications.len() > 32
        {
            return Err(
                "rollover configuration differs from the exact local service and resources",
            );
        }
        let recipient = NodeId::try_from_str(&config.scope.recipient_node)
            .map_err(|_| "invalid rollover recipient")?;
        let recipient_key = crate::session_listener::decode_hex(&config.recipient_public_key_hex)
            .ok_or("invalid rollover recipient key")?;
        if node_key_fingerprint(&recipient_key) != Some(config.scope.recipient_fingerprint)
            || !verifier
                .sealed_peer_verifier()
                .is_some_and(|pins| pins.matches_pin(&recipient, &recipient_key))
        {
            return Err("rollover recipient differs from the exact admitted verifier pin");
        }
        let public = crate::session_listener::decode_hex(&config.authority_public_key_hex)
            .ok_or("invalid locator authority public pin")?;
        let anchor = config
            .genesis
            .anchor(&config.scope, digest(&public))
            .map_err(|_| "invalid rollover genesis")?;
        let floor = match config.retained_checkpoint {
            Some(floor) => floor,
            None if config.provision => checkpoint(anchor, anchor, anchor, 1, None),
            None => {
                return Err("rollover requires an independently retained controller checkpoint");
            }
        };
        let recovery_export = config.recovery_directory.as_deref().map(|directory| {
            if [&config.authority_directory, &config.journal_directory].into_iter().any(|private| {
                directory.starts_with(private) || private.starts_with(directory)
            }) {
                return Err("recovery export directory must be separate from authority and journal storage");
            }
            RecoveryExport::open(directory, &config.scope)
        }).transpose()?;
        let signer = LocatorSigner::open(&config.authority_directory, config.scope, public)?;
        let mut journal = Journal::open(
            &config.journal_directory,
            signer,
            config.genesis,
            floor,
            config.provision,
        )?;
        if config.reconcile {
            journal.reconcile()?;
        }
        journal.current()?;
        Ok(Some(Self {
            journal,
            publications: config.publications,
            proposal: config.proposal,
            recovery_export,
            recovery_export_pending: false,
            client_limits: AcceptLimits {
                max_circuits: CLIENT_PUBLICATION_CAPACITY,
                max_streams: CLIENT_PUBLICATION_CAPACITY,
                ..AcceptLimits::default()
            },
        }))
    }

    #[cfg(feature = "onion-internal-probe")]
    pub(crate) fn set_client_limits(&mut self, limits: AcceptLimits) {
        self.client_limits = limits;
    }

    #[cfg(feature = "onion-internal-probe")]
    pub(crate) fn has_candidate_proposal(&self) -> Result<bool> {
        let active = self.journal.current()?.active;
        Ok(self.proposal.as_ref().is_some_and(|proposal| proposal.locator != active.locator))
    }

    /// Fingerprint of the authority verified by the opened Client journal.
    #[cfg(feature = "direct-owner-placement")]
    pub(crate) fn client_observer_authority_fingerprint(&self) -> Digest {
        harw_protocol::onion_rollover::digest(self.journal.public_key())
    }

    pub(crate) fn active_spec(&self) -> Result<OnionServiceSpec> {
        let view = self.journal.current()?;
        self.spec(&view.active)
    }

    pub(crate) async fn launch(
        mut self,
        manager: OnionServiceManager,
        intake: StreamIntake,
        spec: OnionServiceSpec,
        remote_dir: &Path,
        startup: crate::session_listener::InitialOnionDispatch,
    ) -> Result<RunningRollover> {
        let publication_fence = Arc::new(ClientPublicationFence::managed(
            remote_dir,
            self.journal.anchor()?,
        )?);
        let view = self.journal.current()?;
        self.journal.retain_active_publication(&publication_fence, &view)?;
        // A durable decision can outlive a failed publisher startup. Recover
        // its signed export before waiting on Tor, once the local floor agrees.
        self.publish_recovery(&view);
        let (owner, gate, mut receipts) = RolloverAdmissionOwner::from_durable_routes(
            self.journal.scope().clone(),
            self.journal.genesis_locator()?,
            routes(&view, false, false),
        )
        .map_err(|_| "rollover admission could not be established")?;
        let recovered_probe = view
            .active_handover()
            .map(|state| self.probe(state.offer.clone()))
            .transpose()?;
        let mut primary = manager
            .start(
                &spec.id,
                |_| {},
                listener(
                    &intake,
                    &gate,
                    recovered_probe.as_ref().map(|(_, probe)| probe.clone()),
                    &publication_fence,
                    startup.clone(),
                ),
            )
            .map_err(|_| "current rollover publisher could not start")?;
        let Some(publication) = primary.wait_published(PUBLICATION_BUDGET).await else {
            primary
                .stop_and_confirm()
                .await
                .map_err(|_| "current rollover publisher teardown could not be confirmed")?;
            return Err("current rollover publisher could not become live");
        };
        if !matches_publication(self.journal.scope(), &view.active, &publication) {
            primary
                .stop_and_confirm()
                .await
                .map_err(|_| "current rollover publisher teardown could not be confirmed")?;
            return Err("current rollover publisher differs from the journal");
        }
        if startup.is_open() {
            crate::session_listener::project_onion_locator(Some(publication.locator()));
        }
        tracing::info!(checkpoint = %blake3::Hash::from_bytes(view.checkpoint), "rollover journal checkpoint");
        let (shutdown, mut stop) = watch::channel(false);
        let status = primary.status();
        #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
        let binding = FleetPublication {
            logical: self.journal.genesis_locator()?,
            gate: gate.clone(),
            startup: startup.clone(),
            status: std::sync::Arc::new(std::sync::RwLock::new(primary.status())),
        };
        #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
        let fleet_status = binding.status.clone();
        let task = tokio::spawn(async move {
            let ready = tokio::select! {
                biased;
                () = wait_for_shutdown(&mut stop) => false,
                ready = startup.wait() => ready,
            };
            if !ready {
                primary.stop_and_join().await;
                return;
            }
            let mut primary = Some(primary);
            let mut candidate = None;
            let mut probe_owner = None;
            let rotate = self.rotate(
                &manager,
                &intake,
                &owner,
                &gate,
                &mut primary,
                &mut candidate,
                &mut probe_owner,
                &mut receipts,
                &publication_fence,
                startup,
                #[cfg(feature = "onion-fleet")]
                fleet_status,
            );
            let result = tokio::select! {
                biased;
                () = wait_for_shutdown(&mut stop) => Ok(()),
                result = rotate => result,
            };
            if let Err(error) = result {
                tracing::warn!(error, "managed Onion rollover paused");
                if self
                    .journal
                    .current()
                    .is_ok_and(|view| view.pending.is_some())
                {
                    if let Err(error) = self.abort(&owner) {
                        tracing::warn!(
                            error,
                            "managed Onion rollover could not durably cancel its reservation"
                        );
                    }
                    if let Err(error) = retire_candidate(&mut candidate, &mut probe_owner).await {
                        tracing::warn!(error, "managed Onion candidate withdrawal incomplete");
                    }
                }
            }
            let mut export_retry = tokio::time::interval_at(
                tokio::time::Instant::now() + RECOVERY_EXPORT_RETRY,
                RECOVERY_EXPORT_RETRY,
            );
            export_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            while self.journal.current().is_ok() {
                tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut stop) => break,
                    _ = export_retry.tick(), if self.recovery_export_pending => {
                        if let Ok(view) = self.journal.current() {
                            self.publish_recovery(&view);
                        }
                    }
                    request = receipts.recv() => {
                        let Some(request) = request else { break; };
                        self.receipt(request, &owner, false, false).await;
                    }
                }
            }
            drop(owner);
            drop(probe_owner);
            drop(recovered_probe);
            if let Some(candidate) = candidate {
                candidate.stop_and_join().await;
            }
            if let Some(primary) = primary {
                primary.stop_and_join().await;
            }
            crate::session_listener::project_onion_locator(None);
        });
        Ok(RunningRollover {
            shutdown,
            status,
            task: Some(task),
            #[cfg(feature = "onion-fleet")]
            binding,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn rotate(
        &mut self,
        manager: &OnionServiceManager,
        intake: &StreamIntake,
        owner: &RolloverAdmissionOwner,
        gate: &RolloverAdmission,
        primary: &mut Option<OnionSupervisor>,
        candidate: &mut Option<OnionCandidatePublisher>,
        probe_owner: &mut Option<RolloverProbeOwner>,
        receipts: &mut mpsc::Receiver<CommitReceiptRequest>,
        publication_fence: &Arc<ClientPublicationFence>,
        startup: crate::session_listener::InitialOnionDispatch,
        #[cfg(feature = "onion-fleet")] fleet_status: ActivePublisher,
    ) -> Result<()> {
        let view = self.journal.current()?;
        let Some(proposal) = self.proposal.clone() else {
            if view.pending.is_some() {
                self.abort(owner)?;
            }
            return Ok(());
        };
        if proposal.offer_lifetime_ms == 0
            || proposal.offer_lifetime_ms > MAX_OFFER_LIFETIME_MS
            || proposal.drain_ms > MAX_OFFER_LIFETIME_MS
        {
            return Err("rollover proposal bounds are invalid");
        }
        if view.active.locator == proposal.locator && view.pending.is_none() {
            return Ok(());
        }
        let target: OnionLocator = proposal
            .locator
            .parse()
            .map_err(|_| "invalid rollover proposal locator")?;
        if view.staged {
            // The old publisher's exact process receipt cannot authorize a
            // cutover after restart. Consume that reservation with an abort.
            self.abort(owner)?;
            return Ok(());
        }
        let remaining =
            |until_ms: u64| now_ms().map(|now| Duration::from_millis(until_ms.saturating_sub(now)));
        let pending_remaining = if let Some(offer) = view.pending.as_ref() {
            if offer.offer.candidate.locator != proposal.locator || !offer.offer.is_live(now_ms()?) {
                self.abort(owner)?;
                return Ok(());
            }
            Some(remaining(offer.offer.expires_at_ms)?)
        } else {
            None
        };
        let turn = {
            let queued = manager.wait_candidate_turn();
            let expires = async {
                match pending_remaining {
                    Some(remaining) => tokio::time::sleep(remaining).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(queued, expires);
            loop {
                tokio::select! {
                    biased;
                    () = &mut expires => {
                        self.abort(owner)?;
                        return Ok(());
                    }
                    turn = &mut queued => break turn.map_err(|_| "Client candidate turn is unavailable")?,
                    request = receipts.recv() => {
                        let Some(request) = request else { return Ok(()); };
                        self.receipt(request, owner, false, false).await;
                        self.journal.current()?;
                    }
                }
            }
        };
        let view = self.journal.current()?;
        let predecessor_budget = view
            .pending
            .as_ref()
            .map(|offer| remaining(offer.offer.expires_at_ms))
            .transpose()?
            .map_or(PUBLICATION_BUDGET, |remaining| PUBLICATION_BUDGET.min(remaining));
        // The supervisor can relaunch while startup waits for the other
        // Onion plane. Reserve against its current live process publication.
        let predecessor = primary
            .as_ref()
            .ok_or("rollover predecessor publisher is missing")?
            .wait_published(predecessor_budget)
            .await
            .ok_or("rollover predecessor publisher is unavailable")?;
        if !matches_publication(self.journal.scope(), &view.active, &predecessor) {
            return Err("rollover predecessor publication differs from the journal");
        }
        let offer = match view.pending {
            Some(offer) => {
                if !offer.offer.is_live(now_ms()?) {
                    self.abort(owner)?;
                    return Ok(());
                }
                offer
            }
            None => {
                let anticipated = RouteVersion {
                    generation: view.next_generation()?,
                    locator: proposal.locator.clone(),
                };
                self.spec(&anticipated)?;
                self.journal.reserve(
                    view.revision,
                    &predecessor,
                    &target,
                    proposal.offer_lifetime_ms,
                )?
            }
        };
        let high_water = LocatorGeneration::new(offer.offer.prior_high_water)
            .map_err(|_| "invalid rollover high-water counter")?;
        let spec = self.spec(&offer.offer.candidate)?;
        let (probe, route) = self.probe(offer.clone())?;
        *probe_owner = Some(probe);
        let publisher = match manager.start_candidate_with_turn(
            turn,
            &predecessor,
            high_water,
            spec,
            |_| {},
            listener(
                intake,
                gate,
                Some(route),
                publication_fence,
                startup,
            ),
        ) {
            Ok(publisher) => publisher,
            Err(_) => {
                self.abort(owner)?;
                return Err("candidate publisher could not reserve its scope");
            }
        };
        *candidate = Some(publisher);
        let publisher = candidate.as_ref().ok_or("candidate publisher is missing")?;
        let expires = offer.offer.expires_at_ms;
        let publication = {
            let attempt = publisher.wait_published(PUBLICATION_BUDGET.min(remaining(expires)?));
            tokio::pin!(attempt);
            loop {
                tokio::select! {
                    biased;
                    () = predecessor.retired() => break None,
                    resolved = &mut attempt => break resolved,
                    request = receipts.recv() => {
                        let Some(request) = request else { break None; };
                        self.receipt(request, owner, false, false).await;
                        self.journal.current()?;
                    }
                }
            }
        };
        let Some(publication) = publication else {
            self.abort(owner)?;
            retire_candidate(candidate, probe_owner).await?;
            return Ok(());
        };
        if !matches_publication(self.journal.scope(), &offer.offer.candidate, &publication) {
            self.abort(owner)?;
            retire_candidate(candidate, probe_owner).await?;
            return Ok(());
        }
        owner.replace_durable_routes(routes(&self.journal.current()?, true, false));
        let probe = probe_owner
            .as_ref()
            .ok_or("candidate probe owner is missing")?;
        let deadline = tokio::time::sleep(remaining(expires)?);
        tokio::pin!(deadline);
        let mut retained_stage = None;
        let decision = loop {
            tokio::select! {
                biased;
                () = predecessor.retired() => break None,
                () = publication.retired() => break None,
                () = &mut deadline => break None,
                () = probe.wait_for_probe() => {
                    let mut revision = self.journal.current()?.revision;
                    if retained_stage.is_none() {
                        let Some(staging) = probe.staged() else { continue; };
                        revision = match self.journal.record_staged(revision, &publication, &staging).await {
                            Ok(revision) => revision,
                            Err(_) => {
                                self.journal.current()?;
                                continue;
                            }
                        };
                        // Later probes may observe different challenges for
                        // this offer. The commit must use the journaled one.
                        retained_stage = Some(staging);
                        owner.replace_durable_routes(routes(&self.journal.current()?, true, false));
                    }
                    if !proposal.commit_on_staged {
                        continue;
                    }
                    let staging = retained_stage.as_ref().ok_or("durable candidate stage is missing")?;
                    match self.journal.commit(
                        revision,
                        &predecessor,
                        &publication,
                        staging,
                        proposal.drain_ms,
                        || owner.hold_current_mutations(),
                    ).await {
                        Ok(decision) => break Some(decision),
                        Err(_) => {
                            self.journal.current()?;
                        }
                    }
                }
                request = receipts.recv() => {
                    let Some(request) = request else { break None; };
                    self.receipt(request, owner, true, false).await;
                    self.journal.current()?;
                }
            }
        };
        let Some(decision) = decision else {
            self.abort(owner)?;
            retire_candidate(candidate, probe_owner).await?;
            return Ok(());
        };
        let committed = self.journal.current()?;
        self.journal.retain_active_publication(publication_fence, &committed)?;
        owner.replace_durable_routes(routes(&committed, false, true));
        #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
        {
            let publisher = candidate
                .as_ref()
                .ok_or("committed candidate publisher is missing")?;
            *fleet_status
                .write()
                .map_err(|_| "Fleet publication status is unavailable")? = publisher.status();
        }
        self.publish_recovery(&committed);
        crate::session_listener::project_onion_locator(Some(publication.locator()));
        tracing::info!(checkpoint = %blake3::Hash::from_bytes(self.journal.current()?.checkpoint), "rollover journal checkpoint");
        let DecisionKind::Commit { drain_until_ms } = decision.decision.kind else {
            return Err("rollover cutover did not carry a drain deadline");
        };
        let drain = tokio::time::sleep(remaining(drain_until_ms)?);
        tokio::pin!(drain);
        loop {
            tokio::select! {
                biased;
                () = &mut drain => break,
                request = receipts.recv() => {
                    let Some(request) = request else { break; };
                    self.receipt(request, owner, false, true).await;
                    self.journal.current()?;
                }
            }
        }
        let confirmed = self
            .journal
            .current()?
            .active_handover()
            .is_some_and(|state| state.progress.committed == state.progress.required);
        tracing::info!(
            required = 1,
            staged = 1,
            committed = u8::from(confirmed),
            "signed Onion drain deadline reached"
        );
        let publisher = candidate
            .as_ref()
            .ok_or("committed candidate publisher is missing")?;
        {
            let retirement = async {
                if let Some(old) = primary.as_mut() {
                    let result = old
                        .stop_and_confirm()
                        .await
                        .map_err(|_| "predecessor publisher teardown could not be confirmed");
                    primary.take();
                    result?;
                }
                promote_committed_publisher(publisher).await
            };
            tokio::pin!(retirement);
            let mut accept_receipts = true;
            loop {
                tokio::select! {
                    biased;
                    result = &mut retirement => break result?,
                    request = receipts.recv(), if accept_receipts => {
                        if let Some(request) = request {
                            // Admission still enforces the signed drain deadline.
                            // The committed candidate can confirm during teardown.
                            self.receipt(request, owner, false, true).await;
                            self.journal.current()?;
                        } else {
                            accept_receipts = false;
                        }
                    }
                }
            }
        }
        owner.replace_durable_routes(routes(&self.journal.current()?, false, false));
        Ok(())
    }

    async fn receipt(
        &mut self,
        request: CommitReceiptRequest,
        owner: &RolloverAdmissionOwner,
        expose_pending: bool,
        drain: bool,
    ) {
        let (action, responder) = request.into_parts();
        let response = match action {
            CommitReceiptAction::Read(id) => self.journal.read_confirmation(id).map_err(|_| ()),
            CommitReceiptAction::Confirm(evidence) => self
                .journal
                .confirm_client_committed(&evidence)
                .await
                .map(Some)
                .map_err(|_| ()),
        };
        if response.as_ref().is_ok_and(Option::is_some)
            && let Ok(view) = self.journal.current()
        {
            owner.replace_durable_routes(routes(&view, expose_pending, drain));
        }
        let _ = responder.send(response);
    }

    fn abort(&mut self, owner: &RolloverAdmissionOwner) -> Result<()> {
        self.journal.abort(self.journal.current()?.revision)?;
        let view = self.journal.current()?;
        owner.replace_durable_routes(routes(&view, false, false));
        self.publish_recovery(&view);
        tracing::info!(checkpoint = %blake3::Hash::from_bytes(view.checkpoint), "rollover journal checkpoint");
        Ok(())
    }

    fn publish_recovery(&mut self, view: &View) {
        let Some(export) = self.recovery_export.as_ref() else {
            return;
        };
        match export.publish(view) {
            Ok(()) => self.recovery_export_pending = false,
            Err(error) => {
                if !self.recovery_export_pending {
                    tracing::warn!(error, "could not refresh the local Onion rollover recovery bundle");
                }
                self.recovery_export_pending = true;
            }
        }
    }

    fn spec(&self, version: &RouteVersion) -> Result<OnionServiceSpec> {
        let locator = locator(version)?;
        let mut matching = self
            .publications
            .iter()
            .filter(|storage| storage.locator == version.locator);
        let storage = matching
            .next()
            .ok_or("rollover publication storage was not independently provisioned")?;
        if matching.next().is_some() || storage.state == storage.cache {
            return Err("rollover publication storage is ambiguous");
        }
        PrivateDirectory::open(&storage.state)?;
        PrivateDirectory::open(&storage.cache)?;
        let mut config = OnionServerConfig::new(storage.state.clone(), storage.cache.clone());
        config.nickname = storage.nickname.clone();
        config.virtual_port = locator.port();
        config.expected_locator = Some(locator.clone());
        config.limits = self.client_limits;
        if OnionServer::stored_identity(&config)
            .ok()
            .flatten()
            .as_ref()
            != Some(&locator)
        {
            return Err("rollover publication key does not match the recorded locator");
        }
        Ok(OnionServiceSpec {
            id: OnionServiceId::new(CLIENT_ONION_SERVICE)
                .map_err(|_| "invalid client service ID")?,
            plane: OnionPlane::Client,
            locator_generation: LocatorGeneration::new(version.generation)
                .map_err(|_| "invalid publication generation")?,
            config,
        })
    }

    fn probe(&self, offer: SignedOffer) -> Result<(RolloverProbeOwner, RolloverProbeRoute)> {
        RolloverProbeOwner::authorize(
            self.journal.scope(),
            self.journal.public_key(),
            self.journal.anchor()?,
            offer,
        )
        .map_err(|_| "candidate probe reservation is invalid")
    }
}

pub(crate) struct RunningRollover {
    shutdown: watch::Sender<bool>,
    status: crate::session_listener::OnionPublicationStatus,
    task: Option<JoinHandle<()>>,
    #[cfg(feature = "onion-fleet")]
    binding: FleetPublication,
}

#[cfg(all(target_os = "linux", feature = "onion-fleet"))]
type ActivePublisher =
    std::sync::Arc<std::sync::RwLock<watch::Receiver<harw_onion::OnionPublisherStatus>>>;

#[cfg(all(target_os = "linux", feature = "onion-fleet"))]
struct FleetPublication {
    logical: OnionLocator,
    gate: RolloverAdmission,
    startup: crate::session_listener::InitialOnionDispatch,
    status: ActivePublisher,
}

impl RunningRollover {
    #[cfg(all(target_os = "linux", feature = "onion-fleet"))]
    pub(crate) fn fleet_binding(&self) -> (OnionLocator, harw_session_host::FleetTurnCurrent) {
        let gate = self.binding.gate.clone();
        let status = self.binding.status.clone();
        let startup = self.binding.startup.clone();
        let shutdown = self.shutdown.subscribe();
        (
            self.binding.logical.clone(),
            std::sync::Arc::new(move || {
                startup.is_open() && !*shutdown.borrow() && status.read().is_ok_and(|status| {
                matches!(&*status.borrow(), harw_onion::OnionPublisherStatus::Published(publication)
                    if gate.current_publication(publication))
            })
            }),
        )
    }


    pub(crate) fn initial_status(&self) -> crate::session_listener::OnionPublicationStatus {
        self.status.clone()
    }

    pub(crate) async fn stop_and_join(mut self) {
        self.shutdown.send_replace(true);
        if let Some(task) = self.task.take()
            && task.await.is_err()
        {
            tracing::warn!("managed Onion rollover shutdown could not be confirmed");
        }
    }
}

impl Drop for RunningRollover {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

async fn wait_for_shutdown(stop: &mut watch::Receiver<bool>) {
    drop(stop.wait_for(|requested| *requested).await);
}

async fn retire_candidate(
    candidate: &mut Option<OnionCandidatePublisher>,
    probe: &mut Option<RolloverProbeOwner>,
) -> Result<()> {
    drop(probe.take());
    if let Some(publisher) = candidate.as_mut() {
        let result = publisher
            .stop_and_confirm()
            .await
            .map_err(|_| "candidate publisher teardown could not be confirmed");
        candidate.take();
        result?;
    }
    Ok(())
}

fn routes(view: &View, expose_pending: bool, drain: bool) -> CommittedRoutes {
    let active = view.active.clone();
    let mut candidate = None;
    let mut draining = None;
    let mut handover = None;
    if let Some(offer) = view.pending.as_ref().filter(|_| expose_pending) {
        candidate = Some(offer.offer.candidate.clone());
        handover = Some(HandoverState {
            offer: offer.clone(),
            decision: None,
            progress: HandoverProgress {
                required: 1,
                staged: u16::from(view.staged),
                committed: 0,
            },
        });
    } else if let Some(state) = view.completed.last() {
        if drain
            && let Some(answer) = &state.decision
            && let DecisionKind::Commit { drain_until_ms } = answer.decision.kind
        {
            draining = Some((state.offer.offer.prior.clone(), drain_until_ms));
        }
        handover = Some(state.clone());
    }
    CommittedRoutes {
        active,
        admit_mutations: true,
        candidate,
        draining,
        handover,
        completed: Arc::clone(&view.completed),
    }
}

fn listener(
    intake: &StreamIntake,
    gate: &RolloverAdmission,
    probe: Option<RolloverProbeRoute>,
    publication_fence: &Arc<ClientPublicationFence>,
    startup: crate::session_listener::InitialOnionDispatch,
) -> impl Fn(
    harw_onion::AcceptedOnionStream,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
+ Clone
+ Send
+ Sync
+ 'static {
    let intake = intake.clone();
    let gate = gate.clone();
    let fence = Arc::clone(publication_fence);
    move |stream| {
        let open = startup.is_open();
        let (intake, gate, probe) = (intake.clone(), gate.clone(), probe.clone());
        let fence = Arc::clone(&fence);
        Box::pin(async move {
            if !open {
                return;
            }
            let _ = intake
                .serve_managed_rollover(stream, gate, probe, HANDSHAKE_BUDGET)
                .await;
            drop(fence);
        })
    }
}
