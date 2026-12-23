//! Fleet UI composition through the existing independent SDK authority.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_tui::hosted::{
    FleetFuture, FleetPage, FleetPeerView, FleetPrepared, FleetReceiptRow, FleetWorkerView,
    HostedConnector, HostedFleetSource, PreparedFleetAction,
};
use harwness_sdk::{
    ConnectionProfile, NodeContext, OperatorCommandEvent, OperatorCommandProfile,
    OperatorCommandReceipt, OperatorCommandState, OperatorCommandStatus,
    fleet::{
        FleetClient, FleetCoordinator, FleetHandover, FleetHandoverOutcome, FleetHandoverReceipt,
        FleetLocalCandidate, FleetOperationId, FleetPeer, FleetProcess, FleetSnapshot, FleetWorker,
        FleetWorkerProfile,
    },
};

use super::{PinnedSource, Route, alias_store, target_from_record};

mod config;
mod journal;

#[derive(Clone)]
struct Named {
    pinned: Arc<PinnedSource>,
    profile: ConnectionProfile,
    peer: journal::Peer,
}

impl Named {
    fn resolve(origin: &PinnedSource, alias: &str) -> Result<Self, String> {
        let row = alias_store()?
            .get(alias)
            .map_err(display)?
            .ok_or("Fleet alias is not enrolled.")?;
        let target = target_from_record(&row)?;
        let pins = origin.enrollment.current_pins().map_err(display)?;
        let pinned = Arc::new(PinnedSource::from_target(
            origin.enrollment.clone(),
            target,
            &pins,
        )?);
        pinned.verify().map_err(display)?;
        let Route::Onion(locator) = &pinned.route else {
            return Err("Fleet requires an explicitly pinned Onion alias.".into());
        };
        let peer = journal::Peer {
            alias: pinned.alias.clone(),
            node: pinned.node().to_owned(),
            pin: pinned.fingerprint.clone(),
            onion: locator.to_string(),
        };
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": &peer.alias,
                "server_node_id": &peer.node,
                "server_public_key_hex": &pinned.pin,
                "onion": &peer.onion,
            })
            .to_string(),
        )
        .map_err(display)?;
        Ok(Self {
            pinned,
            profile,
            peer,
        })
    }

    fn full_peer(&self) -> journal::FullPeer {
        journal::FullPeer {
            peer: self.peer.clone(),
            public_key: self.pinned.pin.clone(),
        }
    }

    async fn rollover(
        &self,
    ) -> Result<Option<Arc<harw_session_remote::rollover::MountedRollover>>, String> {
        self.pinned.managed_owner().await
    }

    fn view(&self) -> FleetPeerView {
        FleetPeerView {
            alias: self.peer.alias.clone(),
            node: self.peer.node.clone(),
            pin: self.peer.pin.clone(),
            onion: self.peer.onion.clone(),
        }
    }
}

struct ConfiguredWorker {
    peer: Named,
    profile: FleetWorkerProfile,
    control: String,
}

#[derive(Clone)]
struct Coordinator {
    peer: Named,
    fleet: FleetClient,
}

#[derive(Debug, PartialEq, Eq)]
struct SuccessorSelection {
    operation: String,
    generation: u64,
    mode: journal::RouteMode,
}

struct SelectionFence {
    path: PathBuf,
    text: String,
    digest: String,
}

impl SelectionFence {
    fn current(&self) -> bool {
        config::still_current(&self.path, &self.text)
    }
}

struct Inner {
    origin: Arc<PinnedSource>,
    selection: Arc<SelectionFence>,
    settings: config::Config,
    configured: Vec<ConfiguredWorker>,
    candidate: Option<Named>,
    context: NodeContext,
    approved: Arc<Vec<Named>>,
    active: Arc<AtomicBool>,
    configured_hub: Result<Named, String>,
}

#[derive(Clone)]
pub(super) struct Source(Arc<Inner>);

impl Source {
    pub(super) async fn from_pinned(
        origin: Arc<PinnedSource>,
    ) -> Result<Arc<dyn HostedFleetSource>, String> {
        origin.verify_caller().await.map_err(display)?;
        origin.verify().map_err(display)?;
        let enrollment = &origin.enrollment;
        let (settings_path, settings_text, settings) =
            config::load(&enrollment.home, &enrollment.profile)?;
        let configured_hub = Named::resolve(&origin, &settings.hub_alias);
        let mut approved: Vec<_> = configured_hub.iter().cloned().collect();
        let mut configured = Vec::new();
        for row in &settings.workers {
            let item = Named::resolve(&origin, &row.alias).and_then(|peer| {
                let profile = FleetWorkerProfile::new(peer.profile.clone(), &row.control_onion)
                    .map_err(display)?;
                Ok(ConfiguredWorker {
                    peer,
                    profile,
                    control: row.control_onion.clone(),
                })
            });
            if let Ok(item) = item {
                approved.push(item.peer.clone());
                configured.push(item);
            }
        }
        let candidate = settings
            .local
            .as_ref()
            .and_then(|local| Named::resolve(&origin, &local.alias).ok());
        approved.extend(candidate.clone());
        let approved = Arc::new(approved);
        let active = Arc::new(AtomicBool::new(true));
        let context = context(&origin, &approved).await?;
        let selection = Arc::new(SelectionFence {
            path: settings_path,
            digest: blake3::hash(settings_text.as_bytes()).to_hex().to_string(),
            text: settings_text,
        });
        let source = Self(Arc::new(Inner {
            origin,
            selection,
            settings,
            configured,
            candidate,
            context,
            approved,
            active,
            configured_hub,
        }));
        source.verify().await?;
        Ok(Arc::new(source))
    }

    async fn verify(&self) -> Result<(), String> {
        if !self.0.active.load(Ordering::Acquire) {
            return Err("This Fleet view has been retired.".into());
        }
        self.0.origin.verify_caller().await.map_err(display)?;
        self.0.origin.verify().map_err(display)?;
        if !self.0.active.load(Ordering::Acquire) || !self.0.selection.current() {
            return Err("The Fleet selection changed. Reopen /fleet.".into());
        }
        Ok(())
    }

    fn selection(&self) -> Result<(Named, Option<SuccessorSelection>), String> {
        self.selection_from(&self.records()?)
    }

    fn selection_from(
        &self,
        records: &journal::Records,
    ) -> Result<(Named, Option<SuccessorSelection>), String> {
        let hub = self.configured_hub()?;
        hub.pinned.verify().map_err(display)?;
        match retained_successor(
            records,
            &self.0.origin.enrollment.caller,
            &self.0.settings.fleet,
            &hub.full_peer(),
            &self.0.selection.digest,
            self.0.candidate.as_ref().map(Named::full_peer).as_ref(),
        )? {
            None => Ok((hub.clone(), None)),
            Some(binding) if binding.mode == journal::RouteMode::RetainedCandidate => {
                let named = self
                    .0
                    .candidate
                    .as_ref()
                    .ok_or("The committed successor is unavailable.")?;
                named.pinned.verify().map_err(display)?;
                Ok((named.clone(), Some(binding)))
            }
            Some(binding) => Ok((hub.clone(), Some(binding))),
        }
    }

    fn configured_hub(&self) -> Result<&Named, String> {
        self.0.configured_hub.as_ref().map_err(Clone::clone)
    }

    async fn observe(&self) -> Result<(Coordinator, FleetSnapshot), String> {
        self.verify().await?;
        let (peer, selected) = self.selection()?;
        let fleet = coordinator(
            &self.0.context,
            &peer,
            &self.0.settings.fleet,
            &self.0.approved,
            &self.0.active,
            &self.0.selection,
        )?;
        let snapshot = fleet.snapshot().await.map_err(display)?;
        self.verify().await?;
        let (current_peer, current_selection) = self.selection()?;
        if current_peer.full_peer() != peer.full_peer() || current_selection != selected {
            return Err(
                "The Fleet coordinator selection changed during readback. Refresh Status.".into(),
            );
        }
        let current = Coordinator { peer, fleet };
        if let Some(binding) = selected {
            verify_successor_role(snapshot.coordinator(), binding.generation)?;
            if binding.mode == journal::RouteMode::ConfiguredReturn {
                self.local_candidate(&current, &snapshot).map_err(|error| {
                    format!("Returning to a retired Fleet hub requires a fresh local preparation for its current generation. {error}")
                })?;
            }
        }
        Ok((current, snapshot))
    }

    fn local_candidate(
        &self,
        current: &Coordinator,
        snapshot: &FleetSnapshot,
    ) -> Result<(Named, Arc<FleetLocalCandidate>, String), String> {
        let local = self
            .0
            .settings
            .local
            .as_ref()
            .ok_or("No local candidate selection is configured.")?;
        let named = self
            .0
            .candidate
            .as_ref()
            .ok_or("The local candidate needs an independently pinned alias.")?;
        let (text, prepared) = config::prepared(local)?;
        if prepared.profile != self.0.origin.enrollment.profile
            || prepared.fleet != snapshot.fleet_id()
            || prepared.local.node != named.peer.node
            || crate::owner_hub::fixed_pin(&prepared.local.key_blake3)
                .map(hex)
                .as_deref()
                != Some(named.peer.pin.as_str())
            || prepared.local.onion != named.peer.onion
        {
            return Err("The local role configuration does not match the current profile, Fleet and candidate pin.".into());
        }
        let id = FleetOperationId::new(local.preparation_id.as_str()).map_err(display)?;
        let candidate = current
            .fleet
            .load_local_candidate(snapshot, &named.profile, &prepared.journal, &id)
            .map_err(display)?;
        Ok((named.clone(), candidate, text))
    }

    fn select<'a>(
        &'a self,
        current: &Coordinator,
        snapshot: &FleetSnapshot,
        node: &str,
    ) -> Result<(&'a ConfiguredWorker, FleetWorker), String> {
        let mut valid = self
            .0
            .configured
            .iter()
            .filter(|row| row.peer.peer.node == node)
            .filter_map(|row| {
                current
                    .fleet
                    .select_worker(snapshot, &row.profile)
                    .ok()
                    .map(|worker| (row, worker))
            });
        let selected = valid
            .next()
            .ok_or("No exact current worker and locally pinned session profile match this row.")?;
        if valid.next().is_some() {
            return Err(
                "More than one local profile matches this worker. Select one Fleet binding.".into(),
            );
        }
        Ok(selected)
    }

    fn legacy_route(
        &self,
        original: &Named,
        receipt: &FleetHandoverReceipt,
    ) -> Option<journal::HandoverRoute> {
        let hub = self.configured_hub().ok()?;
        let baseline = hub.full_peer();
        let predecessor = original.full_peer();
        let candidate = self.0.candidate.as_ref()?;
        if baseline != predecessor
            || !receipt_peer_matches(receipt.candidate(), &candidate.peer)
            || hub.pinned.verify().is_err()
            || candidate.pinned.verify().is_err()
        {
            return None;
        }
        Some(journal::HandoverRoute {
            config_digest: self.0.selection.digest.clone(),
            baseline,
            predecessor,
            candidate: candidate.full_peer(),
            predecessor_generation: receipt.predecessor_generation(),
        })
    }

    fn journal(&self) -> Result<journal::Journal, String> {
        journal::Journal::open(&self.0.origin.enrollment.profile_dir).map_err(display)
    }

    fn records(&self) -> Result<journal::Records, String> {
        journal::Journal::read(&self.0.origin.enrollment.profile_dir).map_err(display)
    }

    fn record(
        &self,
        peer: &Named,
        id: &str,
        kind: journal::Kind,
        token: String,
    ) -> journal::Record {
        journal::Record {
            id: id.into(),
            fleet: self.0.settings.fleet.clone(),
            caller: self.0.origin.enrollment.caller.clone(),
            source: peer.peer.clone(),
            kind,
            token,
            settled: false,
            handover_route: None,
            committed_generation: None,
        }
    }
}

impl HostedFleetSource for Source {
    fn status(&self) -> FleetFuture<'_, FleetPage> {
        Box::pin(async move {
            let (current, snapshot) = self.observe().await?;
            let local = self.local_candidate(&current, &snapshot);
            let preparation = match &local {
                Ok(_) => "Local preparation matches the current Owner and predecessor. The predecessor will verify publisher readiness.".into(),
                Err(error) => format!("{error} {}", config::hint(self.0.settings.local.as_ref())),
            };
            let workers = snapshot
                .workers()
                .map(|row| {
                    let pin = hex(row.fingerprint);
                    let alias = self
                        .0
                        .configured
                        .iter()
                        .find(|cfg| {
                            cfg.peer.peer.node == row.node_id
                                && cfg.peer.peer.pin == pin
                                && cfg.control == row.control_onion
                        })
                        .map(|cfg| cfg.peer.peer.alias.clone());
                    let selectable = self.select(&current, &snapshot, &row.node_id).is_ok();
                    FleetWorkerView {
                        node: row.node_id,
                        pin,
                        control: row.control_onion,
                        alias,
                        adopted_generation: row.adopted_generation,
                        revoked: row.revoked,
                        selectable,
                    }
                })
                .collect();
            Ok(FleetPage {
                fleet: snapshot.fleet_id().into(),
                hub: current.peer.view(),
                coordinator: snapshot.coordinator(),
                revision: snapshot.membership_revision(),
                workers,
                candidate: local.ok().map(|(named, _, _)| named.view()),
                preparation,
            })
        })
    }

    fn worker(&self, node: String) -> FleetFuture<'_, Arc<dyn HostedConnector>> {
        Box::pin(async move {
            let (current, snapshot) = self.observe().await?;
            let (selected, _) = self.select(&current, &snapshot, &node)?;
            selected.peer.pinned.verify().map_err(display)?;
            Ok(selected.peer.pinned.clone() as Arc<dyn HostedConnector>)
        })
    }

    fn prepare_handover(&self) -> FleetFuture<'_, FleetPrepared> {
        Box::pin(async move {
            let (current, snapshot) = self.observe().await?;
            let (destination, candidate, candidate_text) =
                self.local_candidate(&current, &snapshot).map_err(|error| {
                    format!("{error} {}", config::hint(self.0.settings.local.as_ref()))
                })?;
            let operation = current
                .fleet
                .prepare_handover(candidate, operation_id()?)
                .map_err(display)?;
            let receipt = operation.receipt();
            let mut record = self.record(
                &current.peer,
                receipt.operation_id(),
                journal::Kind::Handover,
                receipt.token().map_err(display)?,
            );
            record.handover_route = Some(journal::HandoverRoute {
                config_digest: self.0.selection.digest.clone(),
                baseline: self.configured_hub()?.full_peer(),
                predecessor: current.peer.full_peer(),
                candidate: destination.full_peer(),
                predecessor_generation: receipt.predecessor_generation(),
            });
            valid_handover_receipt(&record)?;
            let confirmation = transfer_confirmation(receipt, &snapshot);
            let source = self.clone();
            Ok(FleetPrepared {
                confirmation,
                action: Box::new(Transfer {
                    source,
                    current,
                    destination,
                    candidate_text,
                    operation,
                    record,
                    workers: reviewed_workers(&snapshot),
                }),
            })
        })
    }

    fn process_profiles(&self, node: String) -> FleetFuture<'_, Vec<OperatorCommandProfile>> {
        Box::pin(async move {
            let (current, snapshot) = self.observe().await?;
            let (selected, _) = self.select(&current, &snapshot, &node)?;
            let commands = self
                .0
                .context
                .operator_commands(&selected.peer.profile)
                .map_err(display)?;
            let commands = match selected.peer.rollover().await? {
                Some(owner) => commands.with_managed_rollover(owner).map_err(display)?,
                None => commands,
            };
            let connection = Box::pin(commands.connect()).await.map_err(display)?;
            self.verify().await?;
            selected.peer.pinned.verify().map_err(display)?;
            Ok(connection.profiles().to_vec())
        })
    }

    fn prepare_process(&self, node: String, profile: String) -> FleetFuture<'_, FleetPrepared> {
        Box::pin(async move {
            let (current, snapshot) = self.observe().await?;
            let (selected, worker) = self.select(&current, &snapshot, &node)?;
            let id = operation_id()?;
            let fleet = match selected.peer.rollover().await? {
                Some(owner) => current
                    .fleet
                    .clone()
                    .with_managed_worker(&selected.peer.profile, owner)
                    .map_err(display)?,
                None => current.fleet.clone(),
            };
            let process = fleet
                .prepare_process(&worker, &profile, id.clone())
                .await
                .map_err(display)?;
            self.verify().await?;
            let offered = process.profile();
            let record = self.record(
                &selected.peer,
                id.as_str(),
                journal::Kind::Process {
                    profile: offered.id.clone(),
                },
                process.receipt().token(),
            );
            let mut confirmation = vec![
                format!("Fleet {}", snapshot.fleet_id()),
                format!(
                    "Coordinator {} · membership revision {}",
                    current.peer.peer.node,
                    snapshot.membership_revision()
                ),
                format!(
                    "Worker {} ({})",
                    selected.peer.peer.alias, selected.peer.peer.node
                ),
                format!("Worker pin {}", selected.peer.peer.pin),
                format!("Worker control {}", selected.control),
                format!("Fixed C1 execution profile {}", offered.id),
                format!("Account {}", offered.account),
                format!("Working directory {}", offered.cwd),
                format!("Command digest {}", hex(process.command_digest())),
                format!("Original request {}", id.as_str()),
            ];
            confirmation.extend(
                offered
                    .argv
                    .iter()
                    .enumerate()
                    .map(|(i, arg)| format!("argv[{i}] {arg:?}")),
            );
            Ok(FleetPrepared {
                confirmation,
                action: Box::new(Process {
                    source: self.clone(),
                    current,
                    process,
                    record,
                }),
            })
        })
    }

    fn receipts(&self) -> FleetFuture<'_, Vec<FleetReceiptRow>> {
        Box::pin(async move {
            self.verify().await?;
            let caller = &self.0.origin.enrollment.caller;
            Ok(self
                .records()?
                .entries(caller, &self.0.settings.fleet)
                .map(|row| FleetReceiptRow {
                    id: row.id.clone(),
                    title: format!(
                        "{} · {} ({}) · {}",
                        match &row.kind {
                            journal::Kind::Handover => "Handover",
                            journal::Kind::Process { .. } => "Fixed process",
                        },
                        row.source.alias,
                        row.source.node,
                        if row.settled {
                            "recorded"
                        } else {
                            "pending or outcome unknown"
                        }
                    ),
                })
                .collect())
        })
    }

    fn lookup(&self, selector: String) -> FleetFuture<'_, String> {
        Box::pin(async move {
            self.verify().await?;
            let caller = &self.0.origin.enrollment.caller;
            let record = self
                .records()?
                .entries(caller, &self.0.settings.fleet)
                .find(|row| row.id == selector)
                .cloned()
                .ok_or("No receipt belongs to this enrolled caller and Fleet.")?;
            let original = Named::resolve(&self.0.origin, &record.source.alias)?;
            if original.peer != record.source {
                return Err(
                    "The original receipt source or pin changed. Outcome remains unconfirmed."
                        .into(),
                );
            }
            let approved = Arc::new(vec![original.clone()]);
            let context = context(&self.0.origin, &approved).await?;
            let (text, settle, committed_generation, recovered_route) = match &record.kind {
                journal::Kind::Handover => {
                    let receipt = valid_handover_receipt(&record)?;
                    if record
                        .handover_route
                        .as_ref()
                        .is_some_and(|route| route.predecessor != original.full_peer())
                    {
                        return Err(
                            "The original full pin changed. Outcome remains unconfirmed.".into(),
                        );
                    }
                    let fleet = coordinator(
                        &context,
                        &original,
                        &record.fleet,
                        &approved,
                        &self.0.active,
                        &self.0.selection,
                    )?;
                    let outcome = fleet.handover_outcome(&receipt).await.map_err(display)?;
                    let generation = match outcome {
                        FleetHandoverOutcome::Committed { generation } => Some(generation),
                        _ => None,
                    };
                    let recovered_route = if generation.is_some() && record.handover_route.is_none()
                    {
                        self.legacy_route(&original, &receipt)
                    } else {
                        None
                    };
                    (
                        handover_text(outcome),
                        generation.is_some(),
                        generation,
                        recovered_route,
                    )
                }
                journal::Kind::Process { .. } => {
                    let receipt = OperatorCommandReceipt::parse(&record.token).map_err(display)?;
                    let reader = context.fleet_receipts().with_current_trust(trust(
                        &approved,
                        &self.0.active,
                        &self.0.selection,
                    ));
                    let reader = match original.rollover().await? {
                        Some(owner) => reader
                            .with_managed_worker(&original.profile, owner)
                            .map_err(display)?,
                        None => reader,
                    };
                    let status = reader
                        .process(&original.profile, &receipt)
                        .await
                        .map_err(display)?;
                    verify_process_reply(&record, &status)?;
                    (process_text(&status), process_done(&status), None, None)
                }
            };
            self.verify().await?;
            let mut routing_note = "";
            if let Some(generation) = committed_generation {
                if record.handover_route.is_some() {
                    self.journal()?.record_commit(&record, generation)?;
                    routing_note = "\nRefresh Status to verify the current successor authority.";
                } else if let Some(route) = recovered_route {
                    self.journal()?.recover_commit(&record, generation, route)?;
                    routing_note = "\nSaved the exact successor route. Refresh Status to verify current authority.";
                } else {
                    self.journal()?.settle(&record)?;
                    routing_note =
                        "\nThe successor route is unconfirmed. Verify the current hub selection.";
                }
            } else if settle {
                self.journal()?.settle(&record)?;
            }
            Ok(format!(
                "Original {} ({}) · request {}\n{text}{routing_note}",
                original.peer.alias, original.peer.node, record.id
            ))
        })
    }

    fn retire(&self) {
        self.0.active.store(false, Ordering::Release);
    }
}

struct Transfer {
    source: Source,
    current: Coordinator,
    destination: Named,
    candidate_text: String,
    operation: FleetHandover,
    record: journal::Record,
    workers: Vec<ReviewedWorker>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ReviewedWorker {
    node: String,
    fingerprint: [u8; 32],
    onion: String,
    revoked: bool,
}

fn reviewed_workers(snapshot: &FleetSnapshot) -> Vec<ReviewedWorker> {
    let mut workers = snapshot
        .workers()
        .map(|worker| ReviewedWorker {
            node: worker.node_id,
            fingerprint: worker.fingerprint,
            onion: worker.control_onion,
            revoked: worker.revoked,
        })
        .collect::<Vec<_>>();
    workers.sort();
    workers
}

impl Transfer {
    fn verify_preparation(&self) -> Result<(), String> {
        let local = self
            .source
            .0
            .settings
            .local
            .as_ref()
            .ok_or("The local preparation was withdrawn.")?;
        if !config::prepare_current(&local.config, &self.candidate_text) {
            return Err("The local candidate configuration changed.".into());
        }
        self.destination.pinned.verify().map_err(display)
    }

    fn verify_review(
        &self,
        snapshot: &FleetSnapshot,
        expected: FleetCoordinator,
    ) -> Result<(), String> {
        if snapshot.coordinator() != expected
            || snapshot.membership_revision() != self.operation.receipt().predecessor_revision()
            || reviewed_workers(snapshot) != self.workers
        {
            return Err("The reviewed Fleet coordinator or Worker membership changed.".into());
        }
        Ok(())
    }

    async fn review_predecessor(&self, outcome: FleetHandoverOutcome) -> Result<(), String> {
        self.source.verify().await?;
        self.verify_preparation()?;
        let expected = match outcome {
            FleetHandoverOutcome::Pending => FleetCoordinator::Fencing,
            FleetHandoverOutcome::Surrendered => FleetCoordinator::Withdrawn,
            _ => return Err("No known handover stage to advance.".into()),
        };
        let snapshot = self.current.fleet.snapshot().await.map_err(display)?;
        self.verify_review(&snapshot, expected)?;
        self.source.verify().await?;
        self.verify_preparation()
    }

    async fn successor_lag(
        &self,
        successor: &FleetClient,
        generation: u64,
    ) -> Result<Vec<String>, String> {
        self.source.verify().await?;
        let snapshot = successor.snapshot().await.map_err(display)?;
        self.source.verify().await?;
        self.verify_review(&snapshot, FleetCoordinator::Active(generation))?;
        Ok(snapshot
            .workers()
            .filter(|worker| !worker.revoked && worker.adopted_generation != Some(generation))
            .map(|worker| worker.node_id)
            .collect())
    }

    async fn adoption_report(&self, successor: &FleetClient, generation: u64) -> String {
        let mut lagging = match self.successor_lag(successor, generation).await {
            Ok(lagging) => lagging,
            Err(error) => return format!("Successor readiness unconfirmed · {error}"),
        };
        // Each advance can adopt at most one of the reviewed Workers.
        // Stop at the first uncertain result, with the last observed lag.
        let mut failure = None;
        for _ in 0..lagging.len() {
            if lagging.is_empty() {
                break;
            }
            if let Err(error) = self.verify_preparation() {
                failure = Some(error);
                break;
            }
            match successor.adopt_handover(&self.operation).await {
                Ok(FleetHandoverOutcome::Committed { generation: found })
                    if found == generation => {}
                Ok(_) => {
                    failure = Some("The original adoption outcome is unconfirmed.".into());
                    break;
                }
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            }
            match self.successor_lag(successor, generation).await {
                Ok(remaining) if remaining.len() < lagging.len() => lagging = remaining,
                Ok(remaining) => {
                    lagging = remaining;
                    break;
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if lagging.is_empty() {
            return format!(
                "Successor authority verified · all reviewed Workers adopted generation {generation}"
            );
        }
        let mut report = format!(
            "Successor authority was verified · Worker adoption still unconfirmed for {}",
            lagging.join(", ")
        );
        if let Some(error) = failure {
            report.push_str(" · ");
            report.push_str(&error);
        }
        report
    }
}

impl PreparedFleetAction for Transfer {
    fn commit(self: Box<Self>) -> FleetFuture<'static, String> {
        Box::pin(async move {
            let mut this = *self;
            this.source.verify().await?;
            this.verify_preparation()?;
            let (current, snapshot) = this.source.observe().await?;
            if current.peer.full_peer() != this.current.peer.full_peer() {
                return Err(
                    "The reviewed Fleet predecessor changed. Prepare another handover.".into(),
                );
            }
            this.verify_review(
                &snapshot,
                FleetCoordinator::Active(this.operation.receipt().predecessor_generation()),
            )?;
            this.verify_preparation()?;
            this.source.journal()?.reserve(this.record.clone())?;
            let first = this.current.fleet.begin_handover(&mut this.operation).await;
            let first = first.map_err(|error| uncertain(&this.record, error))?;
            let transfer = &this;
            let outcome = advance_reviewed(first, this.workers.len(), move |stage| async move {
                transfer.review_predecessor(stage).await?;
                transfer
                    .current
                    .fleet
                    .advance_handover(&transfer.operation)
                    .await
                    .map_err(display)
            })
            .await
            .map_err(|error| uncertain(&this.record, error))?;
            if let FleetHandoverOutcome::Committed { generation } = outcome {
                this.source.verify().await?;
                this.source
                    .journal()?
                    .record_commit(&this.record, generation)
                    .map_err(|error| uncertain(&this.record, error))?;
                let successor = coordinator(
                    &this.source.0.context,
                    &this.destination,
                    &this.record.fleet,
                    &this.source.0.approved,
                    &this.source.0.active,
                    &this.source.0.selection,
                )?;
                return Ok(format!(
                    "{} · {}",
                    handover_text(outcome),
                    this.adoption_report(&successor, generation).await,
                ));
            }
            if matches!(
                outcome,
                FleetHandoverOutcome::Pending | FleetHandoverOutcome::Surrendered
            ) {
                this.review_predecessor(outcome)
                    .await
                    .map_err(|error| uncertain(&this.record, error))?;
            }
            Ok(format!(
                "{} · request {} · use authoritative receipt lookup for readback",
                handover_text(outcome),
                this.record.id
            ))
        })
    }
}

struct Process {
    source: Source,
    current: Coordinator,
    process: FleetProcess,
    record: journal::Record,
}

impl PreparedFleetAction for Process {
    fn commit(self: Box<Self>) -> FleetFuture<'static, String> {
        Box::pin(async move {
            let mut this = *self;
            this.source.verify().await?;
            let journal = this.source.journal()?;
            let (current, _) = this.source.selection_from(journal.records())?;
            if current.full_peer() != this.current.peer.full_peer() {
                return Err(
                    "The reviewed Fleet coordinator changed. Prepare the fixed process again."
                        .into(),
                );
            }
            journal.reserve(this.record.clone())?;
            let mut status = this
                .current
                .fleet
                .commit_process(&mut this.process)
                .await
                .map_err(|error| uncertain(&this.record, error))?;
            while this.process.is_streaming() {
                this.source.verify().await?;
                match this
                    .current
                    .fleet
                    .next_process_event(&mut this.process)
                    .await
                    .map_err(|error| uncertain(&this.record, error))?
                {
                    OperatorCommandEvent::Finished(found) => status = found,
                    OperatorCommandEvent::Output(_) => {}
                    _ => return Err(uncertain(&this.record, "unrecognized command frame")),
                }
            }
            this.source.verify().await?;
            verify_process_reply(&this.record, &status)?;
            if process_done(&status) {
                this.source.journal()?.settle(&this.record)?;
            }
            Ok(format!(
                "Original worker {} · request {}\n{}",
                this.record.source.node,
                this.record.id,
                process_text(&status)
            ))
        })
    }
}

async fn context(origin: &PinnedSource, approved: &[Named]) -> Result<NodeContext, String> {
    let checked = approved
        .iter()
        .map(|row| row.profile.clone())
        .collect::<Vec<_>>();
    let context = NodeContext::from_transport_node(origin.enrollment.local.clone(), &checked)
        .map_err(display)?;
    let owner = origin
        .enrollment
        .onion()
        .await
        .map_err(display)?
        .onion_client_owner();
    Ok(context.with_existing_onion_client(owner))
}

fn trust(
    approved: &Arc<Vec<Named>>,
    active: &Arc<AtomicBool>,
    selection: &Arc<SelectionFence>,
) -> impl Fn(&ConnectionProfile) -> bool + Send + Sync + 'static {
    let approved = approved.clone();
    let active = active.clone();
    let selection = selection.clone();
    move |profile| {
        active.load(Ordering::Acquire)
            && selection.current()
            && approved
                .iter()
                .any(|row| row.profile == *profile && row.pinned.verify().is_ok())
    }
}

fn coordinator(
    context: &NodeContext,
    hub: &Named,
    fleet: &str,
    approved: &Arc<Vec<Named>>,
    active: &Arc<AtomicBool>,
    selection: &Arc<SelectionFence>,
) -> Result<FleetClient, String> {
    context
        .fleet(&hub.profile, Some(fleet))
        .map(|client| client.with_current_trust(trust(approved, active, selection)))
        .map_err(display)
}

fn retained_successor(
    records: &journal::Records,
    caller: &super::receipts::Caller,
    fleet: &str,
    baseline: &journal::FullPeer,
    config_digest: &str,
    candidate: Option<&journal::FullPeer>,
) -> Result<Option<SuccessorSelection>, String> {
    match records.routing(caller, fleet, baseline, config_digest) {
        journal::Routing::Configured => Ok(None),
        journal::Routing::Unconfirmed(reason) => Err(reason.into()),
        journal::Routing::Committed {
            record,
            generation,
            mode,
        } => {
            let receipt = valid_handover_receipt(record)?;
            let saved = record
                .handover_route
                .as_ref()
                .ok_or("The saved successor route is missing.")?;
            if mode == journal::RouteMode::RetainedCandidate && candidate != Some(&saved.candidate)
            {
                return Err("The committed successor pin, address or configured role changed. Current authority is unconfirmed.".into());
            }
            if receipt.predecessor_generation().checked_add(1) != Some(generation) {
                return Err(
                    "The saved successor generation does not match the original receipt.".into(),
                );
            }
            Ok(Some(SuccessorSelection {
                operation: record.id.clone(),
                generation,
                mode,
            }))
        }
    }
}

fn valid_handover_receipt(record: &journal::Record) -> Result<FleetHandoverReceipt, String> {
    let receipt = FleetHandoverReceipt::parse(&record.token).map_err(display)?;
    let caller_pin = crate::owner_hub::fixed_pin(&record.caller.key_fingerprint)
        .ok_or("The retained Fleet receipt has an invalid caller pin.")?;
    if receipt.operation_id() != record.id
        || receipt.fleet_id() != record.fleet
        || !receipt.belongs_to_caller(&record.caller.node, caller_pin)
        || !receipt_peer_matches(receipt.predecessor(), &record.source)
        || record.handover_route.as_ref().is_some_and(|route| {
            route.predecessor.peer != record.source
                || receipt.predecessor_generation() != route.predecessor_generation
                || !receipt_peer_matches(receipt.candidate(), &route.candidate.peer)
        })
    {
        return Err("Saved handover metadata does not match its original receipt.".into());
    }
    Ok(receipt)
}

fn receipt_peer_matches(expected: FleetPeer<'_>, peer: &journal::Peer) -> bool {
    expected.node_id() == peer.node
        && hex(expected.fingerprint()) == peer.pin
        && expected.onion_address() == peer.onion
}

fn verify_successor_role(
    current: FleetCoordinator,
    expected_generation: u64,
) -> Result<(), String> {
    if current == FleetCoordinator::Active(expected_generation) {
        Ok(())
    } else {
        Err("The pinned successor has not confirmed the committed active generation.".into())
    }
}

fn transfer_confirmation(receipt: &FleetHandoverReceipt, snapshot: &FleetSnapshot) -> Vec<String> {
    let mut lines = vec![
        format!("Use this device as hub for Fleet {}", receipt.fleet_id()),
        format!("Original handover request {}", receipt.operation_id()),
        format!(
            "Expected predecessor generation {} · membership revision {}",
            receipt.predecessor_generation(),
            receipt.predecessor_revision()
        ),
    ];
    peer_lines(&mut lines, "Predecessor", receipt.predecessor());
    peer_lines(&mut lines, "Local candidate", receipt.candidate());
    lines.push("Reviewed Worker membership".into());
    lines.extend(snapshot.workers().map(|worker| {
        format!(
            "{} · pin {} · control {} · {} · adopted generation {}",
            worker.node_id,
            hex(worker.fingerprint),
            worker.control_onion,
            if worker.revoked {
                "revoked, may require a retirement fence"
            } else {
                "enrolled"
            },
            worker
                .adopted_generation
                .map_or_else(|| "unconfirmed".into(), |value| value.to_string()),
        )
    }));
    lines
}

fn peer_lines(out: &mut Vec<String>, role: &str, peer: FleetPeer<'_>) {
    out.push(format!("{role} {}", peer.node_id()));
    out.push(format!("{role} pin {}", hex(peer.fingerprint())));
    out.push(format!("{role} Onion route {}", peer.onion_address()));
}

fn operation_id() -> Result<FleetOperationId, String> {
    FleetOperationId::new(harw_types::SessionId::new().as_str()).map_err(display)
}

fn hex(fingerprint: [u8; 32]) -> String {
    blake3::Hash::from_bytes(fingerprint).to_hex().to_string()
}

fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn uncertain(record: &journal::Record, error: impl std::fmt::Display) -> String {
    format!(
        "{error} · request {} remains saved on {}. Use read-only receipt lookup.",
        record.id, record.source.alias
    )
}

async fn advance_reviewed<F>(
    mut outcome: FleetHandoverOutcome,
    reviewed_workers: usize,
    mut advance: impl FnMut(FleetHandoverOutcome) -> F + Send,
) -> Result<FleetHandoverOutcome, String>
where
    F: Future<Output = Result<FleetHandoverOutcome, String>> + Send,
{
    // The predecessor durably fences at most one Worker per Pending advance.
    // Staging/surrender and committing the successor each have a separate step.
    for _ in 0..reviewed_workers.saturating_add(1) {
        if outcome != FleetHandoverOutcome::Pending {
            break;
        }
        outcome = advance(outcome).await?;
    }
    if outcome == FleetHandoverOutcome::Surrendered {
        outcome = advance(outcome).await?;
    }
    Ok(outcome)
}

fn handover_text(outcome: FleetHandoverOutcome) -> String {
    match outcome {
        FleetHandoverOutcome::Unknown => "Handover outcome remains unknown".into(),
        FleetHandoverOutcome::Pending => "Predecessor recorded a pending transfer".into(),
        FleetHandoverOutcome::Surrendered => {
            "Predecessor recorded surrender; successor commit is unconfirmed".into()
        }
        FleetHandoverOutcome::Committed { generation } => {
            format!("Successor committed generation {generation}")
        }
        _ => "Unrecognized handover state; use original receipt lookup".into(),
    }
}

fn verify_process_reply(
    record: &journal::Record,
    status: &OperatorCommandStatus,
) -> Result<(), String> {
    if !matches!(&record.kind, journal::Kind::Process { profile } if profile == &status.profile)
        || status.receipt.token() != record.token
    {
        return Err(uncertain(
            record,
            "the C1 reply did not match the reviewed receipt",
        ));
    }
    Ok(())
}

fn process_done(status: &OperatorCommandStatus) -> bool {
    matches!(
        status.state,
        OperatorCommandState::Exited
            | OperatorCommandState::Cancelled
            | OperatorCommandState::Revoked
            | OperatorCommandState::TimedOut
            | OperatorCommandState::Refused
    )
}

fn process_text(status: &OperatorCommandStatus) -> String {
    format!(
        "Fixed profile {} · {:?} · exit {:?} · signal {:?} · stdout {} B · stderr {} B",
        status.profile,
        status.state,
        status.exit_code,
        status.signal,
        status.stdout_bytes,
        status.stderr_bytes
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use journal::RouteMode::{ConfiguredReturn, ConfiguredSuccessor, RetainedCandidate};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct FixturePeer {
        binding: journal::FullPeer,
        fingerprint: [u8; 32],
    }

    fn peer(node: &str, fingerprint: u8, onion: &str) -> FixturePeer {
        FixturePeer {
            binding: journal::FullPeer {
                peer: journal::Peer {
                    alias: format!("alias-{node}"),
                    node: node.to_owned(),
                    pin: hex([fingerprint; 32]),
                    onion: onion.to_owned(),
                },
                public_key: format!("full-public-pin-{node}"),
            },
            fingerprint: [fingerprint; 32],
        }
    }

    fn handover(
        id: &str,
        config: &str,
        source: &FixturePeer,
        candidate: &FixturePeer,
        generation: u64,
    ) -> journal::Record {
        fn endpoint(peer: &FixturePeer) -> serde_json::Value {
            serde_json::json!({
                "node": peer.binding.peer.node,
                "fingerprint": peer.fingerprint,
                "onion": peer.binding.peer.onion,
            })
        }
        let predecessor = endpoint(source);
        let token = serde_json::json!({
            "version": 1,
            "scope": {
                "fleet": "fleet-fixture",
                "hub": &predecessor,
                "actor": { "node": "origin-caller", "fingerprint": vec![7_u8; 32] },
            },
            "id": id,
            "digest": vec![8_u8; 32],
            "predecessor": { "endpoint": &predecessor, "generation": generation, "revision": 3 },
            "candidate": endpoint(candidate),
        })
        .to_string();
        journal::Record {
            id: id.into(),
            fleet: "fleet-fixture".into(),
            caller: super::super::receipts::Caller {
                node: "origin-caller".into(),
                key_fingerprint: hex([7; 32]),
            },
            source: source.binding.peer.clone(),
            kind: journal::Kind::Handover,
            token,
            settled: false,
            handover_route: Some(journal::HandoverRoute {
                config_digest: config.into(),
                baseline: source.binding.clone(),
                predecessor: source.binding.clone(),
                candidate: candidate.binding.clone(),
                predecessor_generation: generation,
            }),
            committed_generation: None,
        }
    }

    const HUB_A: &str = "bmfqwcylbmfqwcylbmfqwcylbmfqwcylbmfqwcylbmfqwcylbmfqatid.onion:443";
    const HUB_B: &str = "bqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqgctzyd.onion:443";
    const HUB_C: &str = "bugq2dinbugq2dinbugq2dinbugq2dinbugq2dinbugq2dinbug2atid.onion:443";

    fn selected(
        record: &journal::Record,
        generation: u64,
        mode: journal::RouteMode,
    ) -> Option<SuccessorSelection> {
        Some(SuccessorSelection {
            operation: record.id.clone(),
            generation,
            mode,
        })
    }

    #[test]
    fn fleet_reopen_selects_the_exact_committed_route_and_rechecks_live_role() -> TestResult {
        let home = tempfile::tempdir()?;
        let source = peer("hub-a", 3, HUB_A);
        let successor = peer("hub-b", 4, HUB_B);
        let record = handover("handover-one", "configuration-one", &source, &successor, 4);
        valid_handover_receipt(&record)?;
        journal::Journal::open(home.path())?.reserve(record.clone())?;
        let review = |claimed: &super::super::receipts::Caller,
                      scope: &str,
                      baseline: &journal::FullPeer,
                      config: &str,
                      candidate: Option<&journal::FullPeer>| {
            retained_successor(
                &journal::Journal::read(home.path()).map_err(display)?,
                claimed,
                scope,
                baseline,
                config,
                candidate,
            )
        };
        assert!(
            review(
                &record.caller,
                &record.fleet,
                &source.binding,
                "configuration-one",
                Some(&successor.binding)
            )
            .is_err()
        );
        assert!(
            journal::Journal::open(home.path())?
                .settle(&record)
                .is_err()
        );
        assert!(
            journal::Journal::open(home.path())?
                .record_commit(&record, 6)
                .is_err()
        );
        journal::Journal::open(home.path())?.record_commit(&record, 5)?;
        assert_eq!(
            review(
                &record.caller,
                &record.fleet,
                &source.binding,
                "configuration-one",
                Some(&successor.binding)
            )?,
            selected(&record, 5, RetainedCandidate),
        );

        let mut rotated = successor.binding.clone();
        rotated.public_key.push_str("-rotated");
        let mut new_caller = record.caller.clone();
        new_caller.key_fingerprint = hex([9; 32]);
        let mut old_pin_changed = source.binding.clone();
        old_pin_changed.peer.pin = hex([10; 32]);
        let mut original_reenrolled = source.binding.clone();
        original_reenrolled.peer.alias = "new-alias".into();
        original_reenrolled.peer.node = "new-node".into();
        for (caller, baseline, config, candidate) in [
            (
                &record.caller,
                &source.binding,
                "configuration-one",
                Some(&rotated),
            ),
            (
                &new_caller,
                &source.binding,
                "configuration-one",
                Some(&successor.binding),
            ),
            (
                &record.caller,
                &source.binding,
                "edited-config",
                Some(&successor.binding),
            ),
            (
                &record.caller,
                &old_pin_changed,
                "configuration-one",
                Some(&successor.binding),
            ),
            (
                &record.caller,
                &original_reenrolled,
                "configuration-one",
                Some(&successor.binding),
            ),
            (&record.caller, &source.binding, "configuration-one", None),
        ] {
            assert!(review(caller, &record.fleet, baseline, config, candidate).is_err());
        }
        assert_eq!(
            review(
                &record.caller,
                "foreign-fleet",
                &source.binding,
                "configuration-one",
                Some(&successor.binding)
            )?,
            None
        );
        for state in [
            FleetCoordinator::Fencing,
            FleetCoordinator::Standby,
            FleetCoordinator::Withdrawn,
            FleetCoordinator::Active(4),
            FleetCoordinator::Active(6),
        ] {
            assert!(verify_successor_role(state, 5).is_err());
        }
        verify_successor_role(FleetCoordinator::Active(5), 5)?;
        let mut wrong_caller = record.clone();
        wrong_caller.caller = new_caller;
        assert!(valid_handover_receipt(&wrong_caller).is_err());
        Ok(())
    }

    #[test]
    fn fleet_retains_second_handover_and_never_uses_an_old_baseline_implicitly() -> TestResult {
        let home = tempfile::tempdir()?;
        let a = peer("hub-a", 3, HUB_A);
        let b = peer("hub-b", 4, HUB_B);
        let c = peer("hub-c", 5, HUB_C);
        let first = handover("handover-one", "configuration-one", &a, &b, 4);
        let second = handover("handover-two", "configuration-two", &b, &c, 5);
        journal::Journal::open(home.path())?.reserve(first.clone())?;
        assert!(
            journal::Journal::open(home.path())?
                .reserve(second.clone())
                .is_err()
        );
        journal::Journal::open(home.path())?.record_commit(&first, 5)?;
        assert_eq!(
            retained_successor(
                &journal::Journal::read(home.path())?,
                &first.caller,
                &first.fleet,
                &a.binding,
                "configuration-one",
                Some(&b.binding),
            )?,
            selected(&first, 5, RetainedCandidate)
        );
        journal::Journal::open(home.path())?.reserve(second.clone())?;
        let former = || {
            retained_successor(
                &journal::Journal::read(home.path()).map_err(display)?,
                &first.caller,
                &first.fleet,
                &a.binding,
                "configuration-one",
                Some(&b.binding),
            )
        };
        assert!(former().is_err());
        journal::Journal::open(home.path())?.record_commit(&second, 6)?;

        assert!(former().is_err());
        assert_eq!(
            retained_successor(
                &journal::Journal::read(home.path())?,
                &second.caller,
                &second.fleet,
                &b.binding,
                "configuration-two",
                Some(&c.binding),
            )?,
            selected(&second, 6, RetainedCandidate)
        );
        assert!(
            retained_successor(
                &journal::Journal::read(home.path())?,
                &first.caller,
                &first.fleet,
                &a.binding,
                "configuration-two",
                Some(&c.binding),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn fleet_can_return_to_a_retired_enrolled_hub_with_an_explicit_new_configuration() -> TestResult
    {
        let home = tempfile::tempdir()?;
        let a = peer("hub-a", 3, HUB_A);
        let b = peer("hub-b", 4, HUB_B);
        let c = peer("hub-c", 5, HUB_C);
        let first = handover("handover-one", "a-to-b", &a, &b, 1);
        let second = handover("handover-return", "b-to-a", &b, &a, 2);
        let third = handover("handover-three", "a-to-c", &a, &c, 3);
        let route = |base: &FixturePeer, config: &str, candidate: &FixturePeer| {
            retained_successor(
                &journal::Journal::read(home.path()).map_err(display)?,
                &first.caller,
                &first.fleet,
                &base.binding,
                config,
                Some(&candidate.binding),
            )
        };
        journal::Journal::open(home.path())?.reserve(first.clone())?;
        assert!(route(&b, "b-to-a", &a).is_err());
        journal::Journal::open(home.path())?.record_commit(&first, 2)?;
        assert_eq!(
            route(&b, "b-to-a", &a)?,
            selected(&first, 2, ConfiguredSuccessor)
        );
        journal::Journal::open(home.path())?.reserve(second.clone())?;
        assert!(route(&a, "a-to-c", &c).is_err());
        journal::Journal::open(home.path())?.record_commit(&second, 3)?;

        assert!(route(&a, "a-to-b", &b).is_err());
        assert!(route(&b, "old-b-before-return", &a).is_err());
        assert_eq!(
            route(&b, "b-to-a", &a)?,
            selected(&second, 3, RetainedCandidate)
        );
        assert_eq!(
            route(&a, "a-to-c", &c)?,
            selected(&second, 3, ConfiguredReturn)
        );

        journal::Journal::open(home.path())?.reserve(third.clone())?;
        journal::Journal::open(home.path())?.record_commit(&third, 4)?;
        assert!(route(&b, "b-to-a", &a).is_err());
        assert_eq!(
            route(&a, "a-to-c", &c)?,
            selected(&third, 4, RetainedCandidate)
        );
        Ok(())
    }

    #[test]
    fn legacy_settled_receipt_requires_verified_readback_to_restore_a_route() -> TestResult {
        let home = tempfile::tempdir()?;
        let source = peer("hub-a", 3, HUB_A);
        let successor = peer("hub-b", 4, HUB_B);
        let mut legacy = handover(
            "legacy-handover",
            "configuration-one",
            &source,
            &successor,
            4,
        );
        let proposed = legacy
            .handover_route
            .take()
            .ok_or("proposed legacy binding")?;
        legacy.settled = true;
        journal::Journal::open(home.path())?.reserve(legacy.clone())?;
        let restored = || {
            retained_successor(
                &journal::Journal::read(home.path()).map_err(display)?,
                &legacy.caller,
                &legacy.fleet,
                &source.binding,
                "configuration-one",
                Some(&successor.binding),
            )
        };
        assert!(restored().is_err());
        assert!(
            journal::Journal::open(home.path())?
                .record_commit(&legacy, 5)
                .is_err()
        );
        assert!(
            journal::Journal::open(home.path())?
                .recover_commit(&legacy, 7, proposed.clone())
                .is_err()
        );
        journal::Journal::open(home.path())?.recover_commit(&legacy, 5, proposed)?;
        assert_eq!(restored()?, selected(&legacy, 5, RetainedCandidate));
        Ok(())
    }

    #[tokio::test]
    async fn fleet_two_worker_advances_continue_through_equal_pending_outcomes() -> TestResult {
        use FleetHandoverOutcome::{Committed, Pending, Surrendered};

        let mut replies = [Pending, Pending, Surrendered, Committed { generation: 2 }].into_iter();
        let mut requested = Vec::new();
        let outcome = advance_reviewed(Pending, 2, |outcome| {
            requested.push(outcome);
            std::future::ready(replies.next().ok_or("unexpected extra mutation".to_owned()))
        })
        .await?;
        assert_eq!(requested, [Pending, Pending, Pending, Surrendered]);
        assert_eq!(outcome, Committed { generation: 2 });
        Ok(())
    }

    #[tokio::test]
    async fn fleet_advance_stops_at_unknown_error_and_reviewed_budget() -> TestResult {
        use FleetHandoverOutcome::{Pending, Unknown};

        let mut attempts = 0;
        let outcome = advance_reviewed(Pending, 2, |_| {
            attempts += 1;
            std::future::ready(Ok(Unknown))
        })
        .await?;
        assert_eq!(outcome, Unknown);
        assert_eq!(attempts, 1);
        let lost = advance_reviewed(Pending, 2, |_| {
            attempts += 1;
            std::future::ready(Err("reply lost".into()))
        })
        .await;
        assert!(lost.is_err());
        assert_eq!(attempts, 2);
        let outcome = advance_reviewed(Pending, 2, |_| {
            attempts += 1;
            std::future::ready(Ok(Pending))
        })
        .await?;
        assert_eq!(outcome, Pending);
        assert_eq!(attempts, 5);
        Ok(())
    }
}
