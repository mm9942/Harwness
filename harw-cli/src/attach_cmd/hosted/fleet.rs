//! Fleet UI composition through the existing independent SDK authority.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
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

struct SelectionFence {
    path: PathBuf,
    text: String,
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
    coordinator: Mutex<Coordinator>,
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
        let hub = Named::resolve(&origin, &settings.hub_alias)?;
        let mut approved = vec![hub.clone()];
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
            text: settings_text,
        });
        let fleet = coordinator(
            &context,
            &hub,
            &settings.fleet,
            &approved,
            &active,
            &selection,
        )?;
        let source = Self(Arc::new(Inner {
            origin,
            selection,
            settings,
            configured,
            candidate,
            context,
            approved,
            active,
            coordinator: Mutex::new(Coordinator { peer: hub, fleet }),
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

    fn current(&self) -> Result<Coordinator, String> {
        self.0
            .coordinator
            .lock()
            .map(|value| value.clone())
            .map_err(|_| "Fleet view state is unavailable.".into())
    }

    async fn observe(&self) -> Result<(Coordinator, FleetSnapshot), String> {
        self.verify().await?;
        let current = self.current()?;
        let snapshot = current.fleet.snapshot().await.map_err(display)?;
        self.verify().await?;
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

    fn journal(&self) -> Result<journal::Journal, String> {
        journal::Journal::open(&self.0.origin.enrollment.profile_dir).map_err(display)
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
            let record = self.record(
                &current.peer,
                receipt.operation_id(),
                journal::Kind::Handover,
                receipt.token().map_err(display)?,
            );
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
            let process = current
                .fleet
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
                .journal()?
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
                .journal()?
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
            let (text, settle) = match &record.kind {
                journal::Kind::Handover => {
                    let receipt = FleetHandoverReceipt::parse(&record.token).map_err(display)?;
                    if receipt.operation_id() != record.id || receipt.fleet_id() != record.fleet {
                        return Err(
                            "Saved handover metadata does not match its original receipt.".into(),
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
                    (
                        handover_text(outcome),
                        matches!(outcome, FleetHandoverOutcome::Committed { .. }),
                    )
                }
                journal::Kind::Process { .. } => {
                    let receipt = OperatorCommandReceipt::parse(&record.token).map_err(display)?;
                    let status = context
                        .fleet_receipts()
                        .with_current_trust(trust(&approved, &self.0.active, &self.0.selection))
                        .process(&original.profile, &receipt)
                        .await
                        .map_err(display)?;
                    verify_process_reply(&record, &status)?;
                    (process_text(&status), process_done(&status))
                }
            };
            self.verify().await?;
            if settle {
                self.journal()?.settle(&record)?;
            }
            Ok(format!(
                "Original {} ({}) · request {}\n{text}",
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
}

impl PreparedFleetAction for Transfer {
    fn commit(self: Box<Self>) -> FleetFuture<'static, String> {
        Box::pin(async move {
            let mut this = *self;
            this.source.verify().await?;
            this.verify_preparation()?;
            this.source.journal()?.reserve(this.record.clone())?;
            let first = this.current.fleet.begin_handover(&mut this.operation).await;
            let mut outcome = first.map_err(|error| uncertain(&this.record, error))?;
            // Only continue from authenticated, positively known stages.
            // Unknown/error exits and is later handled by read-only lookup.
            for _ in 0..3 {
                if !can_advance(outcome) {
                    break;
                }
                this.source.verify().await?;
                this.verify_preparation()?;
                let next = this
                    .current
                    .fleet
                    .advance_handover(&this.operation)
                    .await
                    .map_err(|error| uncertain(&this.record, error))?;
                if next == outcome {
                    break;
                }
                outcome = next;
            }
            if let FleetHandoverOutcome::Committed { generation } = outcome {
                this.source.verify().await?;
                this.source.journal()?.settle(&this.record)?;
                let successor = coordinator(
                    &this.source.0.context,
                    &this.destination,
                    &this.record.fleet,
                    &this.source.0.approved,
                    &this.source.0.active,
                    &this.source.0.selection,
                )?;
                // Readiness and convergence are separate from commit evidence.
                let adopted = successor.adopt_handover(&this.operation).await;
                this.source.verify().await?;
                let ready = successor
                    .snapshot()
                    .await
                    .is_ok_and(|view| view.coordinator() == FleetCoordinator::Active(generation));
                this.source.verify().await?;
                if ready {
                    *this
                        .source
                        .0
                        .coordinator
                        .lock()
                        .map_err(|_| "Fleet view state is unavailable.")? = Coordinator {
                        peer: this.destination,
                        fleet: successor,
                    };
                }
                return Ok(format!(
                    "{} · {} · {}",
                    handover_text(outcome),
                    if ready {
                        "successor authority verified"
                    } else {
                        "successor readiness unconfirmed"
                    },
                    if adopted.is_ok() {
                        "read worker adoption in Status"
                    } else {
                        "worker adoption incomplete or unavailable"
                    },
                ));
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
            this.source.journal()?.reserve(this.record.clone())?;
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
    lines.push("Affected enrolled workers".into());
    lines.extend(
        snapshot
            .workers()
            .filter(|worker| !worker.revoked)
            .map(|worker| {
                format!(
                    "{} · pin {} · adopted generation {}",
                    worker.node_id,
                    hex(worker.fingerprint),
                    worker
                        .adopted_generation
                        .map_or_else(|| "unconfirmed".into(), |value| value.to_string()),
                )
            }),
    );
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

fn can_advance(outcome: FleetHandoverOutcome) -> bool {
    matches!(
        outcome,
        FleetHandoverOutcome::Pending | FleetHandoverOutcome::Surrendered
    )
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

    #[test]
    fn fleet_does_not_mutate_after_an_unknown_handover() {
        assert!(!can_advance(FleetHandoverOutcome::Unknown));
        assert!(can_advance(FleetHandoverOutcome::Pending));
        assert!(can_advance(FleetHandoverOutcome::Surrendered));
        assert!(!can_advance(FleetHandoverOutcome::Committed {
            generation: 7
        }));
    }
}
