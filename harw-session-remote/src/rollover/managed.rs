use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use harw_protocol::channel::ClientChannel;
use harw_protocol::onion_rollover::{HandoverProgress, HandoverState};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage,
    HandoverSource, ManagedOnionRollover, OnionConnector, RemoteConnection,
};

use super::*;
use crate::connector::rollover::RolloverCarrier;

/// Caller-owned trusted durability and rollback floor, retained independently
/// of the route journal and its backups. A successful compare-and-set means
/// the exact new checkpoint is durable and queryable across process restart.
pub trait CheckpointOwner: Send + Sync {
    fn current(&self, scope: &RouteScope) -> Result<Option<PinCheckpoint>>;

    fn compare_and_set(
        &self,
        scope: &RouteScope,
        expected: Option<PinCheckpoint>,
        next: PinCheckpoint,
    ) -> Result<()>;
}

/// Mount an existing trusted journal or explicitly provision its genesis.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PinMount {
    Existing,
    ProvisionIfAbsent,
    ReconcileExisting,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RolloverPhase {
    Stable,
    Offered,
    Staged,
    Committed,
    Aborted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RolloverStatus {
    pub phase: RolloverPhase,
    pub active_generation: LocatorGeneration,
    pub reserved_high_water: LocatorGeneration,
    /// State reported by the enrolled controller for this exact offer.
    pub progress: Option<HandoverProgress>,
    /// The controller durably confirmed this device's active commit.
    pub commit_confirmed: bool,
    pub drain_until_ms: Option<u64>,
}

/// One recipient's role, local pin journal and independently trusted floor
/// attached to the caller's existing Arti and ChannelManager owner.
pub struct MountedRollover {
    store: Arc<RoutePinStore>,
    scope: RouteScope,
    carrier: ManagedOnionRollover,
    checkpoints: Arc<dyn CheckpointOwner>,
    workflow: Mutex<Workflow>,
    monitor: std::sync::Mutex<Weak<RolloverMonitor>>,
}

pub(crate) struct RolloverMonitor(ConnectCancellation);

impl Drop for RolloverMonitor {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Workflow {
    retained: PinCheckpoint,
    confirmed: Option<Digest>,
}

impl OnionConnector {
    pub fn mount_rollover(
        &self,
        path: &Path,
        enrollment: RolloverEnrollment,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<MountedRollover> {
        MountedRollover::mount(
            RolloverCarrier::desktop(self),
            path,
            enrollment,
            checkpoints,
            mode,
        )
    }
}

impl MountedRollover {
    pub(crate) fn mount(
        carrier: RolloverCarrier,
        path: &Path,
        enrollment: RolloverEnrollment,
        checkpoints: Arc<dyn CheckpointOwner>,
        mode: PinMount,
    ) -> Result<Self> {
        carrier.validate(&enrollment)?;
        let scope = enrollment.scope().clone();
        let prior = checkpoints.current(&scope)?;
        let store = match prior {
            Some(checkpoint) => RoutePinStore::open(path, enrollment, checkpoint)?,
            None if mode == PinMount::ProvisionIfAbsent => {
                RoutePinStore::provision(path, enrollment)?
            }
            None => return Err(RolloverError::Checkpoint),
        };
        let store = Arc::new(store);
        let snapshot = if mode == PinMount::ReconcileExisting {
            store.reconcile()?
        } else {
            store.current()?
        };
        let carrier = carrier.manage(store.clone())?;
        let retained = snapshot.checkpoint();
        retain(&scope, checkpoints.as_ref(), prior, retained)?;
        Ok(MountedRollover {
            store,
            scope,
            carrier,
            checkpoints,
            workflow: Mutex::new(Workflow {
                retained,
                confirmed: None,
            }),
            monitor: std::sync::Mutex::new(Weak::new()),
        })
    }
}

impl MountedRollover {
    pub(crate) fn monitor_session(self: &Arc<Self>) -> Arc<RolloverMonitor> {
        let mut current = self
            .monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = current
            .upgrade()
            .filter(|monitor| !monitor.0.is_cancelled())
        {
            return active;
        }
        let monitor = Arc::new(RolloverMonitor(ConnectCancellation::new()));
        *current = Arc::downgrade(&monitor);
        let cancellation = monitor.0.clone();
        let owner = Arc::downgrade(self);
        tokio::spawn(async move {
            let _retire = cancellation.clone().drop_guard();
            let interval = Duration::from_secs(30);
            let mut tick = tokio::time::interval_at(Instant::now() + interval, interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return,
                    _ = tick.tick() => {}
                }
                let Some(owner) = owner.upgrade() else {
                    return;
                };
                if owner.synchronize(&cancellation).await.is_err() {
                    return;
                }
            }
        });
        monitor
    }

    /// Check the exact genesis locator and full peer key of a local profile.
    pub fn matches_profile(&self, profile: &ConnectionProfile) -> bool {
        let enrollment = self.store.enrollment();
        profile.node_id() == &enrollment.peer
            && profile.public_key() == enrollment.remote_key.as_slice()
            && profile
                .onion()
                .is_some_and(|locator| locator.to_string() == enrollment.root.locator)
    }

    /// Match the exact local recipient independently selected by this caller.
    pub fn matches_recipient(&self, identity: &harw_node_transport::NodeIdentity) -> bool {
        let enrollment = self.store.enrollment();
        identity.node_id.as_str() == enrollment.scope.recipient_node
            && identity.public_key == enrollment.recipient_key
    }

    /// Read the durable pin and retain the resolved checkpoint without dialing.
    pub async fn status(&self) -> Result<RolloverStatus> {
        let mut workflow = self.workflow.lock().await;
        let current = self.store.current()?;
        self.retain(&mut workflow, &current)?;
        Ok(status(&current, None, None, workflow.confirmed))
    }

    /// Fetch the exact controller's current progress without staging,
    /// committing, probing a candidate or acknowledging an operation.
    pub async fn preflight(&self, cancellation: &ConnectCancellation) -> Result<RolloverStatus> {
        let workflow = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(RolloverError::Probe),
            workflow = self.workflow.lock() => workflow,
        };
        let current = self.store.current()?;
        if self.checkpoints.current(&self.scope)? != Some(current.checkpoint()) {
            return Err(RolloverError::Checkpoint);
        }
        let handover = self
            .carrier
            .read_handover(current.revision(), HandoverSource::Active, cancellation)
            .await?;
        let progress = handover.as_ref().map(|state| state.progress);
        let phase = handover.as_ref().map(|state| match &state.decision {
            Some(decision) => decision_phase(decision),
            None if current.pending().is_some() => RolloverPhase::Staged,
            None => RolloverPhase::Offered,
        });
        let mut report = status(&current, phase, progress, workflow.confirmed);
        report.drain_until_ms = handover
            .as_ref()
            .and_then(|state| state.decision.as_ref())
            .and_then(|decision| match decision.decision.kind {
                DecisionKind::Commit { drain_until_ms } => Some(drain_until_ms),
                DecisionKind::Abort => None,
            });
        Ok(report)
    }

    /// Consume at most the exact signed transition reported for this scope.
    /// A staged peer can retrieve its decision on the proven candidate if
    /// the old Onion goes away. Business effects are never replayed here.
    pub async fn synchronize(&self, cancellation: &ConnectCancellation) -> Result<RolloverStatus> {
        let result = self.synchronize_once(cancellation).await;
        if result.is_err() && !cancellation.is_cancelled() {
            self.carrier.retire_current();
        }
        result
    }

    /// Synchronize within the caller's existing absolute connection budget.
    pub fn synchronize_before<'a>(
        &'a self,
        deadline: Instant,
        cancellation: &'a ConnectCancellation,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<RolloverStatus>> + Send + 'a>,
    > {
        Box::pin(async move {
            by_deadline(deadline, cancellation, self.synchronize(cancellation)).await
        })
    }

    async fn synchronize_once(&self, cancellation: &ConnectCancellation) -> Result<RolloverStatus> {
        let mut workflow = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(RolloverError::Probe),
            workflow = self.workflow.lock() => workflow,
        };
        let current = self.store.current()?;
        self.retain(&mut workflow, &current)?;
        self.confirm(&mut workflow, &current, cancellation).await?;
        let revision = current.revision();
        let handover = match self
            .carrier
            .read_handover(revision, HandoverSource::Active, cancellation)
            .await
        {
            Ok(Some(state)) => Some(state),
            Ok(None) if current.pending().is_none() => None,
            Ok(None) => {
                self.carrier
                    .read_handover(revision, HandoverSource::StagedCandidate, cancellation)
                    .await?
            }
            Err(RolloverError::Connect(error))
                if error.is_retryable() && current.pending().is_some() =>
            {
                self.carrier
                    .read_handover(revision, HandoverSource::StagedCandidate, cancellation)
                    .await?
            }
            Err(error) => return Err(error),
        };
        let Some(handover) = handover else {
            return Ok(status(&current, None, None, workflow.confirmed));
        };
        let (current, phase, mut progress) = self
            .advance(&mut workflow, current, handover, cancellation)
            .await?;
        self.confirm(&mut workflow, &current, cancellation).await?;
        if phase == RolloverPhase::Committed
            && progress.required == 1
            && workflow.confirmed == Some(current.active_record())
        {
            progress.staged = 1;
            progress.committed = 1;
        }
        Ok(status(
            &current,
            Some(phase),
            Some(progress),
            workflow.confirmed,
        ))
    }

    /// Acquire service I/O only after checking the exact durable route and
    /// independently retained floor. No ordinary profile address is used.
    pub fn acquire_channel<'a>(
        &'a self,
        channel: ClientChannel,
        purpose: &'a [u8],
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &'a ConnectCancellation,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Arc<RemoteConnection>>> + Send + 'a>,
    > {
        Box::pin(async move {
            let _workflow = self.authorize_acquisition(deadline, cancellation).await?;
            self.carrier
                .acquire_channel(channel, purpose, options, deadline, cancellation)
                .await
        })
    }

    /// Negotiate a separately authorized Terminal socket on the exact active
    /// managed publication and the caller's existing deadline.
    #[cfg(feature = "terminal")]
    pub async fn connect_terminal(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::terminal::TerminalConnection> {
        let _workflow = self.authorize_acquisition(deadline, cancellation).await?;
        self.carrier.terminal(deadline, cancellation).await
    }

    /// Negotiate one separately authorized Command socket on the exact active
    /// managed publication. Its operation remains single-use.
    #[cfg(feature = "operator-command")]
    pub async fn connect_operator_command(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::operator_command::Connection> {
        let _workflow = self.authorize_acquisition(deadline, cancellation).await?;
        self.carrier.operator_command(deadline, cancellation).await
    }

    /// One caller-owned visit. Dropping its lease closes precisely its reused
    /// channel, even while the target and other visits remain active.
    pub async fn acquire_visit(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        lease: &mut Option<crate::channel_manager::UniqueChannelLease<RemoteConnection>>,
    ) -> Result<Arc<RemoteConnection>> {
        let _workflow = self.authorize_acquisition(deadline, cancellation).await?;
        self.carrier
            .acquire_visit(
                channel,
                purpose,
                options,
                deadline,
                cancellation,
                Some(lease),
            )
            .await
    }

    /// Retire the exact current cached connection for a closed application visit.
    pub fn retire_visit(&self, channel: ClientChannel, purpose: &[u8], options: &ConnectOptions) {
        self.carrier.retire_visit(channel, purpose, options);
    }

    async fn authorize_acquisition(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<tokio::sync::MutexGuard<'_, Workflow>> {
        let mut workflow = by_deadline(deadline, cancellation, async {
            Ok(self.workflow.lock().await)
        })
        .await?;
        let current = match self.store.current() {
            Ok(current) => current,
            Err(error) => {
                self.carrier.retire_current();
                return Err(error);
            }
        };
        if let Err(error) = self.retain(&mut workflow, &current) {
            self.carrier.retire_current();
            return Err(error);
        }
        if current.committed.is_some() && workflow.confirmed != Some(current.active_record()) {
            return Err(RolloverError::OutcomeUncertain);
        }
        Ok(workflow)
    }

    async fn advance(
        &self,
        workflow: &mut Workflow,
        mut current: PinSnapshot,
        handover: HandoverState,
        cancellation: &ConnectCancellation,
    ) -> Result<(PinSnapshot, RolloverPhase, HandoverProgress)> {
        self.retain(workflow, &current)?;
        if let Some(decision) = &handover.decision {
            let digest = decision.decision.commitment()?;
            if digest == current.lineage() || digest == current.active_record() {
                return Ok((current, decision_phase(decision), handover.progress));
            }
        }
        if let Some(pending) = current.pending() {
            if pending.offer != handover.offer.offer {
                return Err(RolloverError::Stale);
            }
        } else if handover
            .decision
            .as_ref()
            .is_some_and(|decision| matches!(decision.decision.kind, DecisionKind::Abort))
        {
            let decision = handover.decision.ok_or(RolloverError::Invalid)?;
            current = self
                .store
                .replay_aborted(current.revision(), &[(handover.offer, decision)])?;
            self.retain(workflow, &current)?;
            return Ok((current, RolloverPhase::Aborted, handover.progress));
        } else {
            current = self
                .store
                .stage(current.revision(), handover.offer.clone())?;
            self.retain(workflow, &current)?;
        }
        let Some(decision) = handover.decision else {
            self.carrier
                .probe_staged(current.revision(), cancellation)
                .await?;
            let update = self
                .carrier
                .read_handover(
                    current.revision(),
                    HandoverSource::StagedCandidate,
                    cancellation,
                )
                .await?;
            let Some(state) = update else {
                return Ok((current, RolloverPhase::Staged, handover.progress));
            };
            if state.offer.offer != handover.offer.offer {
                return Err(RolloverError::Stale);
            }
            let Some(decision) = state.decision else {
                return Ok((current, RolloverPhase::Staged, state.progress));
            };
            return self
                .finish(workflow, current, decision, state.progress, cancellation)
                .await;
        };
        self.finish(workflow, current, decision, handover.progress, cancellation)
            .await
    }

    async fn finish(
        &self,
        workflow: &mut Workflow,
        current: PinSnapshot,
        decision: SignedDecision,
        progress: HandoverProgress,
        cancellation: &ConnectCancellation,
    ) -> Result<(PinSnapshot, RolloverPhase, HandoverProgress)> {
        if cancellation.is_cancelled() {
            return Err(RolloverError::Probe);
        }
        self.retain(workflow, &current)?;
        let phase = decision_phase(&decision);
        let current = match decision.decision.kind {
            DecisionKind::Abort => self.store.abort(current.revision(), decision)?,
            DecisionKind::Commit { .. } => {
                self.carrier
                    .commit(current.revision(), decision, cancellation)
                    .await?
            }
        };
        self.retain(workflow, &current)?;
        Ok((current, phase, progress))
    }

    async fn confirm(
        &self,
        workflow: &mut Workflow,
        current: &PinSnapshot,
        cancellation: &ConnectCancellation,
    ) -> Result<()> {
        if current.committed.is_some() && workflow.confirmed != Some(current.active_record()) {
            if !self
                .carrier
                .acknowledge_committed(current.revision(), cancellation)
                .await?
            {
                return Err(RolloverError::OutcomeUncertain);
            }
            workflow.confirmed = Some(current.active_record());
        }
        Ok(())
    }

    fn retain(&self, workflow: &mut Workflow, current: &PinSnapshot) -> Result<()> {
        let next = current.checkpoint();
        retain(
            &self.scope,
            self.checkpoints.as_ref(),
            Some(workflow.retained),
            next,
        )?;
        workflow.retained = next;
        Ok(())
    }
}

pub(crate) async fn by_deadline<T>(
    deadline: Instant,
    cancellation: &ConnectCancellation,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if cancellation.is_cancelled() {
        return Err(ConnectFailure::new(
            ConnectStage::Configuration,
            ConnectFailureKind::Cancelled,
        )
        .into());
    }
    if Instant::now() >= deadline {
        return Err(
            ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Timeout).into(),
        );
    }
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Cancelled).into()),
        () = tokio::time::sleep_until(deadline) => Err(ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Timeout).into()),
        result = operation => result,
    }
}

fn retain(
    scope: &RouteScope,
    owner: &dyn CheckpointOwner,
    previous: Option<PinCheckpoint>,
    next: PinCheckpoint,
) -> Result<()> {
    let actual = owner.current(scope)?;
    if actual == Some(next) {
        return Ok(());
    }
    if actual != previous {
        return Err(RolloverError::Checkpoint);
    }
    owner.compare_and_set(scope, previous, next)?;
    if owner.current(scope)? != Some(next) {
        return Err(RolloverError::Checkpoint);
    }
    Ok(())
}

fn decision_phase(decision: &SignedDecision) -> RolloverPhase {
    match decision.decision.kind {
        DecisionKind::Abort => RolloverPhase::Aborted,
        DecisionKind::Commit { .. } => RolloverPhase::Committed,
    }
}

fn status(
    snapshot: &PinSnapshot,
    phase: Option<RolloverPhase>,
    progress: Option<HandoverProgress>,
    confirmed: Option<Digest>,
) -> RolloverStatus {
    let phase = phase.unwrap_or_else(|| {
        if snapshot.pending().is_some() {
            RolloverPhase::Staged
        } else if snapshot.committed.is_some() {
            RolloverPhase::Committed
        } else {
            RolloverPhase::Stable
        }
    });
    RolloverStatus {
        phase,
        active_generation: snapshot.active().generation(),
        reserved_high_water: snapshot.high_water(),
        progress,
        commit_confirmed: confirmed == Some(snapshot.active_record()),
        drain_until_ms: None,
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[tokio::test]
    async fn caller_deadline_and_cancellation_stop_a_queued_workflow() {
        let workflow = tokio::sync::Mutex::new(());
        let held = workflow.lock().await;
        let cancellation = ConnectCancellation::new();
        let expired = by_deadline(Instant::now(), &cancellation, async {
            Ok(workflow.lock().await)
        })
        .await;
        assert!(matches!(
            expired,
            Err(RolloverError::Connect(error)) if error.kind() == ConnectFailureKind::Timeout
        ));
        let deadline = Instant::now() + Duration::from_secs(3);
        let (cancelled, ()) = tokio::join!(
            by_deadline(deadline, &cancellation, async { Ok(workflow.lock().await) }),
            async {
                cancellation.cancel();
            },
        );
        assert!(matches!(
            cancelled,
            Err(RolloverError::Connect(error)) if error.kind() == ConnectFailureKind::Cancelled
        ));
        drop(held);
        assert!(
            by_deadline(deadline, &ConnectCancellation::new(), async {
                Ok(workflow.lock().await)
            })
            .await
            .is_ok()
        );
    }
}
