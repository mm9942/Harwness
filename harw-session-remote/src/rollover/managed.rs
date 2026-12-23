use std::num::NonZeroU64;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use harw_protocol::channel::ClientChannel;
use harw_protocol::onion_rollover::{HandoverProgress, HandoverState, ROTATION_FEATURE};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage,
    HandoverSource, ManagedOnionRollover, OnionConnector, RemoteConnection,
};

use super::*;
use crate::connector::rollover::{ControlIo, RolloverCarrier};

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

#[path = "external_route.rs"]
mod external_route;
pub use external_route::ExternalRolloverRoute;
#[path = "recovery_fetch.rs"]
mod recovery_fetch;

struct Workflow {
    retained: PinCheckpoint,
    confirmed: Option<Digest>,
    synchronized: Option<CompletedSynchronization>,
}

#[derive(Clone, Copy)]
struct CompletedSynchronization {
    completed_at: Instant,
    checkpoint: PinCheckpoint,
    network: NonZeroU64,
}

impl Workflow {
    fn completed_since(&self, requested_at: Instant) -> Option<CompletedSynchronization> {
        self.synchronized
            .filter(|done| done.completed_at >= requested_at && done.checkpoint == self.retained)
    }
}

struct WorkflowFence<'a> {
    // Drop fences the carrier before the workflow lock is released.
    workflow: tokio::sync::MutexGuard<'a, Workflow>,
    carrier: &'a ManagedOnionRollover,
    armed: bool,
}

impl Drop for WorkflowFence<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.carrier.retire_current();
        }
    }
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
        let (carrier, snapshot) =
            carrier.manage(store.clone(), mode == PinMount::ReconcileExisting)?;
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
                synchronized: None,
            }),
            monitor: std::sync::Mutex::new(Weak::new()),
        })
    }
}

/// One opener per connection type, on the current managed publication.
macro_rules! assistant_connect {
    ($method:ident, $connection:ident) => {
        #[doc = concat!("Open a unique dedicated visit as [`crate::", stringify!($connection), "`]")]
        /// on the current publication of this signed Client enrollment.
        pub async fn $method(
            self: &Arc<Self>,
            deadline: Instant,
            cancellation: &ConnectCancellation,
        ) -> Result<crate::$connection> {
            self.connect_assistant(
                crate::$connection::connect_options(),
                deadline,
                cancellation,
            )
            .await
            .map(crate::$connection::new)
        }
    };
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
                if let Err(error) = owner.synchronize(&cancellation).await
                    && !retry_background_synchronization(&error)
                {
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

    /// Binding of this exact enrolled locator authority and its genesis route.
    #[must_use]
    pub fn enrollment_digest(&self) -> harw_types::ContentDigest {
        harw_types::ContentDigest::of(&self.store.enrollment().root_digest)
    }

    /// Digest of the authenticated local caller's full enrolled public key.
    #[must_use]
    pub fn recipient_key_digest(&self) -> harw_types::ContentDigest {
        harw_types::ContentDigest::of(&self.store.enrollment().recipient_key)
    }

    /// Read the durable pin and retain the resolved checkpoint without dialing.
    pub async fn status(&self) -> Result<RolloverStatus> {
        let mut workflow = self.workflow.lock().await;
        let current = self.checked_local_pin(|current| self.retain(&mut workflow, current))?;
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
        let current =
            self.checked_local_pin(|current| self.require_checkpoint(current.checkpoint()))?;
        if current.is_recovering() {
            return Ok(status(&current, None, None, workflow.confirmed));
        }
        let handover = if current.pending().is_some() {
            let io = ControlIo::standalone(cancellation);
            self.read_staged_state(&current, workflow.confirmed, io)
                .await?
                .map(|(_, state)| state)
        } else {
            self.carrier
                .read_handover(current.revision(), HandoverSource::Active, cancellation)
                .await?
        };
        self.require_same_local_pin(&current)?;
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
        let workflow = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(RolloverError::Probe),
            workflow = self.workflow.lock() => workflow,
        };
        self.synchronize_guarded(workflow, cancellation, None).await
    }

    /// Synchronize within the caller's existing absolute connection budget.
    pub fn synchronize_before<'a>(
        &'a self,
        deadline: Instant,
        cancellation: &'a ConnectCancellation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<RolloverStatus>> + Send + 'a>>
    {
        Box::pin(async move {
            let workflow = by_deadline(deadline, cancellation, async {
                Ok(self.workflow.lock().await)
            })
            .await?;
            self.synchronize_guarded(workflow, cancellation, Some(deadline))
                .await
        })
    }

    /// Concurrent channel opens can consume an overlapping successful poll.
    /// Sequential opens still poll normally, and sharing never crosses an
    /// independently retained checkpoint or a platform network generation.
    pub fn synchronize_channel_before<'a>(
        &'a self,
        deadline: Instant,
        cancellation: &'a ConnectCancellation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let requested_at = Instant::now();
            let workflow = by_deadline(deadline, cancellation, async {
                Ok(self.workflow.lock().await)
            })
            .await?;
            if let Some(done) = workflow.completed_since(requested_at)
                && self.carrier.network_is_current(done.network)
            {
                let current = self
                    .checked_local_pin(|current| self.require_checkpoint(current.checkpoint()))?;
                if current.checkpoint() == done.checkpoint && !current.is_recovering() {
                    return Ok(());
                }
            }
            self.synchronize_guarded(workflow, cancellation, Some(deadline))
                .await
                .map(|_| ())
        })
    }

    async fn synchronize_guarded(
        &self,
        workflow: tokio::sync::MutexGuard<'_, Workflow>,
        cancellation: &ConnectCancellation,
        deadline: Option<Instant>,
    ) -> Result<RolloverStatus> {
        let mut fence = WorkflowFence {
            workflow,
            carrier: &self.carrier,
            armed: false,
        };
        let network = self.carrier.network_generation();
        fence.workflow.synchronized = None;
        let io = ControlIo {
            cancellation,
            deadline,
        };
        let observe = self.synchronize_locked(&mut fence, io);
        let result = match deadline {
            Some(deadline) => by_deadline(deadline, cancellation, observe).await,
            None => observe.await,
        };
        if result.is_ok() {
            fence.armed = false;
            if self.carrier.network_is_current(network) {
                fence.workflow.synchronized = Some(CompletedSynchronization {
                    completed_at: Instant::now(),
                    checkpoint: fence.workflow.retained,
                    network,
                });
            }
        } else if let Err(error) = &result {
            fence.armed =
                fence_after_synchronization_error(fence.armed, error, cancellation.is_cancelled());
        }
        result
    }

    /// Import signed history obtained through an independently trusted
    /// recovery channel. It skips dials to predecessors in the supplied history.
    /// Commits and aborts stage as one durable recovery plan. Only the last
    /// committed locator must still respond to a fresh authenticated probe.
    /// A newer chain can extend an existing plan by retaining its signed prefix.
    pub async fn recover_from_chain(
        &self,
        chain: &[(SignedOffer, SignedDecision)],
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<RolloverStatus> {
        let io = ControlIo {
            cancellation,
            deadline: Some(deadline),
        };
        let mut awaiting_final_proof = false;
        let result = by_deadline(deadline, cancellation, async {
            let workflow = self.workflow.lock().await;
            let mut current = self.checked_local_pin(|_| Ok(()))?;
            let suffix = self.store.recovery_suffix(current.revision(), chain)?;
            if cancellation.is_cancelled() {
                return Err(RolloverError::Probe);
            }
            // Only a verified suffix may affect live carriers. After that
            // point even an abort-only edit can leave the journal uncertain.
            let mut fence = WorkflowFence {
                workflow,
                carrier: &self.carrier,
                armed: true,
            };
            self.retain(&mut fence.workflow, &current)?;
            if !suffix.is_empty() {
                if suffix.iter().any(|(_, decision)| {
                    matches!(decision.decision.kind, DecisionKind::Commit { .. })
                }) {
                    current = self.carrier.stage_recovery(current.revision(), suffix)?;
                } else {
                    current = self.store.replay_aborted(current.revision(), suffix)?;
                }
                self.retain(&mut fence.workflow, &current)?;
            }
            if current.is_recovering() {
                awaiting_final_proof = true;
                current = self.finish_recovery(current.revision(), io).await?;
                awaiting_final_proof = false;
                self.retain(&mut fence.workflow, &current)?;
            }
            self.confirm(&mut fence.workflow, &current, io).await?;
            let phase = suffix.last().map(|(_, decision)| decision_phase(decision));
            let report = status(&current, phase, None, fence.workflow.confirmed);
            fence.armed = false;
            Ok(report)
        })
        .await;
        result.map_err(|error| recovery_completion_error(awaiting_final_proof, error))
    }

    async fn synchronize_locked(
        &self,
        fence: &mut WorkflowFence<'_>,
        io: ControlIo<'_>,
    ) -> Result<RolloverStatus> {
        let cancellation = io.cancellation;
        let workflow = &mut fence.workflow;
        let mut current = self.store.current()?;
        self.retain(workflow, &current)?;
        if current.is_recovering() {
            fence.armed = true;
            current = self.finish_recovery(current.revision(), io).await?;
            self.retain(workflow, &current)?;
            self.confirm(workflow, &current, io).await?;
            return Ok(status(
                &current,
                Some(RolloverPhase::Committed),
                None,
                workflow.confirmed,
            ));
        }
        let revision = current.revision();
        let read = |source| self.carrier.read_handover_with(revision, source, io);
        let handover = if current.pending().is_some() {
            self.read_staged_state(&current, workflow.confirmed, io)
                .await?
        } else {
            // Read the exact successor before recovering an earlier ACK.
            // The old publisher may still serve signed state while refusing
            // confirmations, and a pending offer has its own live window.
            let active_confirmed_or_genesis =
                current.committed.is_none() || workflow.confirmed == Some(current.active_record());
            match read(HandoverSource::Active).await {
                Ok(state) => state.map(|state| (HandoverSource::Active, state)),
                Err(error)
                    if can_defer_active_read(&error, active_confirmed_or_genesis)
                        && !cancellation.is_cancelled() =>
                {
                    // This isolated poll never sent its request. Keep
                    // existing carriers only while the same pin and floor
                    // still authorize them, then poll again normally.
                    self.require_same_local_pin(&current)?;
                    if cancellation.is_cancelled() {
                        return Err(error);
                    }
                    return Ok(status(&current, None, None, workflow.confirmed));
                }
                Err(error) => return Err(error),
            }
        };
        let Some((source, handover)) = handover else {
            fence.armed =
                current.committed.is_some() && workflow.confirmed != Some(current.active_record());
            self.confirm(workflow, &current, io).await?;
            return Ok(status(&current, None, None, workflow.confirmed));
        };
        fence.armed = true;
        let (current, phase, mut progress) = self
            .advance(workflow, current, source, handover, io)
            .await?;
        self.confirm(workflow, &current, io).await?;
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

    async fn read_staged_state(
        &self,
        current: &PinSnapshot,
        confirmed: Option<Digest>,
        io: ControlIo<'_>,
    ) -> Result<Option<(HandoverSource, HandoverState)>> {
        // After restart the predecessor's local ACK cache is empty. The
        // exact staged candidate may already be the only reachable route.
        let predecessor_unconfirmed =
            current.committed.is_some() && confirmed != Some(current.active_record());
        read_staged_handover(predecessor_unconfirmed, |source| {
            self.carrier
                .read_handover_with(current.revision(), source, io)
        })
        .await
    }

    async fn finish_recovery(
        &self,
        revision: PinRevision,
        io: ControlIo<'_>,
    ) -> Result<PinSnapshot> {
        self.carrier
            .finish_recovery(revision, io, |expected| self.require_checkpoint(expected))
            .await
    }

    /// Acquire service I/O with the exact durable route and independently
    /// retained floor verified before and after negotiation.
    pub fn acquire_channel<'a>(
        &'a self,
        channel: ClientChannel,
        purpose: &'a [u8],
        mut options: ConnectOptions,
        deadline: Instant,
        cancellation: &'a ConnectCancellation,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Arc<RemoteConnection>>> + Send + 'a>,
    > {
        announce(channel, &mut options);
        Box::pin(
            self.acquire_verified(
                deadline,
                cancellation,
                self.carrier
                    .acquire_channel(channel, purpose, options, deadline, cancellation),
            ),
        )
    }

    /// One caller-owned visit. Dropping its lease closes precisely this
    /// channel, even while the target and other visits remain active.
    /// DoD wake requires an empty lease and always opens a fresh channel.
    pub async fn acquire_visit(
        &self,
        channel: ClientChannel,
        purpose: &[u8],
        mut options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        lease: &mut Option<crate::channel_manager::UniqueChannelLease<RemoteConnection>>,
    ) -> Result<Arc<RemoteConnection>> {
        announce(channel, &mut options);
        self.acquire_verified(
            deadline,
            cancellation,
            self.carrier.acquire_visit(
                channel,
                purpose,
                options,
                deadline,
                cancellation,
                Some(lease),
            ),
        )
        .await
    }

    /// Retire the exact current cached connection for a closed application visit.
    pub fn retire_visit(&self, channel: ClientChannel, purpose: &[u8], options: &ConnectOptions) {
        let mut options = options.clone();
        announce(channel, &mut options);
        self.carrier.retire_visit(channel, purpose, &options);
    }

    /// Connect a dedicated presentation lane on the currently committed Client
    /// publication. Its lease is unique to this visit.
    pub async fn connect_assistant_presentation(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantPresentationConnection> {
        self.connect_assistant(
            crate::assistant_presentation::connect_options(),
            deadline,
            cancellation,
        )
        .await
    }

    /// Connect the independently negotiated history lane with a unique visit on
    /// the current signed and verified Client publication.
    pub async fn connect_assistant_history(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantHistoryConnection> {
        self.connect_assistant(
            crate::assistant_history::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantHistoryConnection::new)
    }

    /// Explicitly require the Assistant history and submit grant on this
    /// signed Client publication. Its lease is unique to this visit.
    pub async fn connect_assistant_conversation(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantConversationConnection> {
        self.connect_assistant(
            crate::assistant_conversation::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantHistoryConnection::new)
        .map(crate::AssistantConversationConnection::new)
    }

    /// Read one submit status on the current publication of this exact
    /// signed Client enrollment, using a distinct OBSERVE-only visit.
    pub async fn connect_assistant_submit_status(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantSubmitStatusConnection> {
        self.connect_assistant(
            crate::assistant_submit_receipt::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantSubmitStatusConnection::new)
    }

    /// Acquire a unique Assistant visit for an explicit cycle preview and start.
    /// No replacement visit is acquired after the preview.
    pub async fn connect_assistant_cycle_start(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantCycleStartConnection> {
        self.connect_assistant(
            crate::assistant_cycle_start::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantCycleStartConnection::new)
    }

    /// Read one activity status on the current publication of this exact
    /// signed Client enrollment, using a distinct OBSERVE-only visit.
    pub async fn connect_assistant_activity(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantActivityConnection> {
        self.connect_assistant(
            crate::assistant_activity::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantActivityConnection::new)
    }

    /// Read one WorkDriver status on the current publication of this exact
    /// signed Client enrollment, using a distinct OBSERVE-only visit.
    pub async fn connect_assistant_work_driver(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantWorkDriverConnection> {
        self.connect_assistant(
            crate::assistant_activity::work_driver_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantWorkDriverConnection::new)
    }

    /// Open a unique dedicated visit for endpoint diagnostics
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_endpoint(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::EndpointConnection> {
        self.connect_assistant(crate::endpoint::connect_options(), deadline, cancellation)
            .await
            .map(crate::EndpointConnection::new)
    }

    /// Open one observation-only request for an explicitly granted creator session.
    pub async fn connect_session_context(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::SessionContextConnection> {
        self.connect_assistant(crate::endpoint::context_options(), deadline, cancellation)
            .await
            .map(crate::SessionContextConnection::new)
    }

    /// Open a unique dedicated visit for one lifecycle request
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_lifecycle(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantLifecycleConnection> {
        self.connect_assistant(
            crate::assistant_lifecycle::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantLifecycleConnection::new)
    }

    /// Open a unique dedicated visit for one settings request
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_settings(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantSettingsConnection> {
        self.connect_assistant(
            crate::assistant_settings::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantSettingsConnection::new)
    }

    /// Open a unique OBSERVE-only visit for one inbox request
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_inbox(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantInboxConnection> {
        self.connect_assistant(
            crate::assistant_inbox::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantInboxConnection::new)
    }

    /// Open a unique OBSERVE-only visit for one device permissions read
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_permissions(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantPermissionsConnection> {
        self.connect_assistant(
            crate::assistant_permissions::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantPermissionsConnection::new)
    }

    /// Open a unique OBSERVE-only visit for one device setup read
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_setup(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantSetupConnection> {
        self.connect_assistant(
            crate::assistant_setup::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantSetupConnection::new)
    }

    /// Open a unique visit for one personal notebook operation
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_workbench(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantWorkbenchConnection> {
        self.connect_assistant(
            crate::assistant_workbench::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantWorkbenchConnection::new)
    }

    /// Open a unique visit for one personal learning operation
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_learning(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantLearningConnection> {
        self.connect_assistant(
            crate::AssistantLearningConnection::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantLearningConnection::new)
    }

    /// Open a unique visit for one personal memory operation
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_memory(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantMemoryConnection> {
        self.connect_assistant(
            crate::AssistantMemoryConnection::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantMemoryConnection::new)
    }

    /// Open a unique visit for one personal planning operation
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_planning(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantPlanningConnection> {
        self.connect_assistant(
            crate::AssistantPlanningConnection::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantPlanningConnection::new)
    }

    /// Open a unique visit for one personal outreach operation
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_outreach(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantOutreachConnection> {
        self.connect_assistant(
            crate::AssistantOutreachConnection::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantOutreachConnection::new)
    }

    /// Open a unique visit for one personal scheduling operation
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_scheduling(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantSchedulingConnection> {
        self.connect_assistant(
            crate::AssistantSchedulingConnection::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantSchedulingConnection::new)
    }

    assistant_connect!(
        connect_assistant_persona_editor,
        AssistantPersonaEditorConnection
    );
    assistant_connect!(
        connect_assistant_learning_control,
        AssistantLearningControlConnection
    );
    assistant_connect!(
        connect_assistant_chat_settings,
        AssistantChatSettingsConnection
    );
    assistant_connect!(connect_assistant_threads, AssistantThreadsConnection);
    assistant_connect!(connect_assistant_intents, AssistantIntentsConnection);
    assistant_connect!(
        connect_assistant_capabilities,
        AssistantCapabilitiesConnection
    );
    assistant_connect!(
        connect_assistant_provisioning,
        AssistantProvisioningConnection
    );
    assistant_connect!(connect_assistant_notices, AssistantNoticesConnection);
    assistant_connect!(connect_assistant_approvals, AssistantApprovalsConnection);
    assistant_connect!(connect_assistant_work_list, AssistantWorkListConnection);
    assistant_connect!(
        connect_assistant_work_control,
        AssistantWorkControlConnection
    );
    assistant_connect!(connect_assistant_watches, AssistantWatchesConnection);
    assistant_connect!(connect_assistant_contact, AssistantContactConnection);
    assistant_connect!(connect_assistant_policy, AssistantPolicyConnection);
    assistant_connect!(connect_assistant_devices, AssistantDevicesConnection);
    assistant_connect!(connect_assistant_notebook2, AssistantNotebook2Connection);
    assistant_connect!(connect_assistant_automation, AssistantAutomationConnection);
    assistant_connect!(connect_assistant_topics, AssistantTopicsConnection);
    assistant_connect!(
        connect_assistant_result_decision,
        AssistantResultDecisionConnection
    );
    assistant_connect!(
        connect_assistant_cooperation,
        AssistantCooperationConnection
    );
    assistant_connect!(connect_assistant_defense, AssistantDefenseConnection);
    assistant_connect!(
        connect_assistant_session_control,
        AssistantSessionControlConnection
    );
    assistant_connect!(connect_assistant_project, AssistantProjectConnection);
    assistant_connect!(
        connect_assistant_conversation_v2,
        AssistantConversationV2Connection
    );

    assistant_connect!(connect_assistant_live, AssistantLiveConnection);
    assistant_connect!(connect_assistant_attachments, AssistantAttachmentConnection);

    /// Open a unique OBSERVE-only visit for one Persona revision read
    /// on the current publication of this signed Client enrollment.
    pub async fn connect_assistant_persona_revision(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantPersonaRevisionConnection> {
        self.connect_assistant(
            crate::assistant_persona_revision::connect_options(),
            deadline,
            cancellation,
        )
        .await
        .map(crate::AssistantPersonaRevisionConnection::new)
    }

    async fn connect_assistant(
        self: &Arc<Self>,
        options: ConnectOptions,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::AssistantPresentationConnection> {
        self.synchronize_channel_before(deadline, cancellation)
            .await?;
        let purpose = harw_types::SessionId::new();
        let mut lease = None;
        let channel = if crate::endpoint::endpoint_features(&options.features) {
            ClientChannel::Endpoint
        } else {
            ClientChannel::Assistant
        };
        let connection = self
            .acquire_visit(
                channel,
                purpose.as_str().as_bytes(),
                options,
                deadline,
                cancellation,
                &mut lease,
            )
            .await?;
        let lease = lease.ok_or(RolloverError::Stale)?;
        let enrollment = self.store.enrollment();
        let source = crate::assistant_submit_receipt::AssistantReceiptSource::managed(
            &enrollment.scope.recipient_node,
            &enrollment.recipient_key,
            self.enrollment_digest(),
        );
        Ok(crate::AssistantPresentationConnection::managed(
            connection,
            enrollment.peer.clone(),
            enrollment.scope.transport_fingerprint,
            source,
            lease,
            Arc::clone(self),
        ))
    }

    #[cfg(feature = "operator-command")]
    pub async fn connect_operator_command(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::operator_command::Connection> {
        self.acquire_verified(
            deadline,
            cancellation,
            self.carrier.operator_command(deadline, cancellation),
        )
        .await
    }

    /// A separate operation may outlive the Chat session that initiated it.
    /// Keep the original route monitored until its command socket is dropped.
    #[cfg(feature = "operator-command")]
    pub async fn connect_monitored_operator_command(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::operator_command::Connection> {
        let mut connection = self
            .connect_operator_command(deadline, cancellation)
            .await?;
        connection.monitor_rollover(Arc::clone(self));
        if connection.route_retired() {
            return Err(RolloverError::Stale);
        }
        Ok(connection)
    }

    #[cfg(feature = "terminal")]
    pub async fn connect_terminal(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::terminal::TerminalConnection> {
        self.connect_monitored_terminal(deadline, cancellation)
            .await
    }

    /// Connect a dedicated Terminal socket and retain its signed handover watcher.
    #[cfg(feature = "terminal")]
    pub async fn connect_monitored_terminal(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::terminal::TerminalConnection> {
        self.connect_monitored_terminal_at(deadline, cancellation, None)
            .await
    }

    /// Connect only on the requested signed active locator record, if supplied.
    #[cfg(feature = "terminal")]
    pub async fn connect_monitored_terminal_at(
        self: &Arc<Self>,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        expected_record: Option<Digest>,
    ) -> Result<crate::terminal::TerminalConnection> {
        let mut connection = self
            .acquire_verified(
                deadline,
                cancellation,
                self.carrier
                    .terminal(deadline, cancellation, expected_record),
            )
            .await?;
        connection.monitor_rollover(Arc::clone(self));
        if connection.route_retired() {
            return Err(RolloverError::Stale);
        }
        Ok(connection)
    }

    /// Reconcile an earlier Open by one List on the current publication. The
    /// origin must come from this enrollment's verified committed history.
    /// An absent receipt is inconclusive; this method never opens or attaches.
    #[cfg(feature = "terminal")]
    pub async fn lookup_terminal_open(
        &self,
        origin: Digest,
        request_id: &str,
        profile: &crate::terminal::TerminalProfileInfo,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Option<crate::terminal::TerminalSnapshot>> {
        self.acquire_verified(
            deadline,
            cancellation,
            self.carrier
                .lookup_terminal_open(origin, request_id, profile, deadline, cancellation),
        )
        .await
    }

    /// Read one session on the independently imported Hub and confirmed Client
    /// publication. This does not poll a new rollover or retry an uncertain read.
    /// The caller must supply the original trust profile selected by Chat.
    pub async fn read_managed_owner_status(
        &self,
        profile: &crate::ConnectionProfile,
        session: harw_types::SessionId,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_protocol::session_wire::OwnerObservationStatus> {
        let outcome = self
            .acquire_verified(
                deadline,
                cancellation,
                self.carrier
                    .read_managed_owner_status(profile, session, deadline, cancellation),
            )
            .await?;
        self.carrier
            .finish_managed_owner_status(outcome, cancellation)
    }

    async fn acquire_verified<T>(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        negotiate: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let current = {
            let mut workflow = by_deadline(deadline, cancellation, async {
                Ok(self.workflow.lock().await)
            })
            .await?;
            let current = self.checked_local_pin(|current| self.retain(&mut workflow, current))?;
            if current.is_recovering() {
                return Err(RolloverError::RecoveryPending);
            }
            if current.committed.is_some() && workflow.confirmed != Some(current.active_record()) {
                return Err(RolloverError::OutcomeUncertain);
            }
            current
        };
        // Channel handshakes have their own route fences. Release the workflow
        // while they run so a slow channel cannot block another lane or cutover.
        let connection = by_deadline(deadline, cancellation, negotiate).await?;
        let _workflow = by_deadline(deadline, cancellation, async {
            Ok(self.workflow.lock().await)
        })
        .await?;
        self.require_same_local_pin(&current)?;
        Ok(connection)
    }

    fn require_same_local_pin(&self, expected: &PinSnapshot) -> Result<()> {
        let current =
            self.checked_local_pin(|verified| self.require_checkpoint(verified.checkpoint()))?;
        // A concurrent workflow can legitimately advance both records. This
        // caller belongs to the old revision, and the new carrier is valid.
        if current.revision() != expected.revision()
            || current.checkpoint() != expected.checkpoint()
        {
            return Err(RolloverError::Stale);
        }
        Ok(())
    }

    // Called with Workflow held. A local authority failure must also stop
    // already-issued channels, which enforce the carrier fence on each call.
    fn checked_local_pin(
        &self,
        check_floor: impl FnOnce(&PinSnapshot) -> Result<()>,
    ) -> Result<PinSnapshot> {
        let result = self.store.current().and_then(|current| {
            check_floor(&current)?;
            Ok(current)
        });
        if result.is_err() {
            self.carrier.retire_current();
        }
        result
    }

    async fn advance(
        &self,
        workflow: &mut Workflow,
        mut current: PinSnapshot,
        source: HandoverSource,
        handover: HandoverState,
        io: ControlIo<'_>,
    ) -> Result<(PinSnapshot, RolloverPhase, HandoverProgress)> {
        let cancellation = io.cancellation;
        self.retain(workflow, &current)?;
        if let Some(decision) = &handover.decision {
            let digest = decision.decision.commitment()?;
            if digest == current.lineage() || digest == current.active_record() {
                return Ok((current, decision_phase(decision), handover.progress));
            }
        }
        if handover.decision.is_none() && !handover.offer.offer.is_live(now_ms()?) {
            let phase = if current.pending().is_some() {
                RolloverPhase::Staged
            } else {
                RolloverPhase::Offered
            };
            return Ok((current, phase, handover.progress));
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
            current = match handover.decision.as_ref() {
                Some(decision) => self.store.stage_committed(
                    current.revision(),
                    handover.offer.clone(),
                    decision,
                )?,
                None => match self.store.stage(current.revision(), handover.offer.clone()) {
                    // The offer can expire between the advisory read and the
                    // journal's own clock check. No candidate was staged.
                    Err(RolloverError::Expired)
                        if now_ms()? >= handover.offer.offer.expires_at_ms =>
                    {
                        self.require_same_local_pin(&current)?;
                        return Ok((current, RolloverPhase::Offered, handover.progress));
                    }
                    staged => staged?,
                },
            };
            self.retain(workflow, &current)?;
        }
        let Some(decision) = handover.decision else {
            let probe = self
                .carrier
                .probe_staged_checked(current.revision(), io, |expected| {
                    self.require_checkpoint(expected)
                })
                .await;
            if let Err(error) = probe {
                let offer_expired = matches!(&error, RolloverError::Expired)
                    && now_ms()? >= handover.offer.offer.expires_at_ms;
                if !can_defer_staged_probe(source, &error, offer_expired)
                    || cancellation.is_cancelled()
                {
                    return Err(error);
                }
                self.require_same_local_pin(&current)?;
                if cancellation.is_cancelled() {
                    return Err(error);
                }
                return Ok((current, RolloverPhase::Staged, handover.progress));
            }
            let update = self
                .carrier
                .read_handover_with(current.revision(), HandoverSource::StagedCandidate, io)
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
                .finish(workflow, current, decision, state.progress, io)
                .await;
        };
        self.finish(workflow, current, decision, handover.progress, io)
            .await
    }

    async fn finish(
        &self,
        workflow: &mut Workflow,
        current: PinSnapshot,
        decision: SignedDecision,
        progress: HandoverProgress,
        io: ControlIo<'_>,
    ) -> Result<(PinSnapshot, RolloverPhase, HandoverProgress)> {
        if io.cancellation.is_cancelled() {
            return Err(RolloverError::Probe);
        }
        self.retain(workflow, &current)?;
        let phase = decision_phase(&decision);
        let current = match decision.decision.kind {
            DecisionKind::Abort => self.store.abort(current.revision(), decision)?,
            DecisionKind::Commit { .. } => {
                self.carrier
                    .commit_checked(current.revision(), decision, io, |expected| {
                        self.require_checkpoint(expected)
                    })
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
        io: ControlIo<'_>,
    ) -> Result<()> {
        if current.committed.is_some() && workflow.confirmed != Some(current.active_record()) {
            if !self
                .carrier
                .acknowledge_committed_checked(current.revision(), io, |expected| {
                    self.require_checkpoint(expected)
                })
                .await?
            {
                return Err(RolloverError::OutcomeUncertain);
            }
            workflow.confirmed = Some(current.active_record());
        }
        // A no-offer poll or a previously acknowledged commit needs no
        // receipt request, but still depends on the independent local floor.
        self.require_same_local_pin(current)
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

    fn require_checkpoint(&self, expected: PinCheckpoint) -> Result<()> {
        if self.checkpoints.current(&self.scope)? != Some(expected) {
            return Err(RolloverError::Checkpoint);
        }
        Ok(())
    }
}

async fn read_staged_handover<F>(
    predecessor_unconfirmed: bool,
    mut read: impl FnMut(HandoverSource) -> F,
) -> Result<Option<(HandoverSource, HandoverState)>>
where
    F: std::future::Future<Output = Result<Option<HandoverState>>>,
{
    let (first, fallback) = if predecessor_unconfirmed {
        (HandoverSource::StagedCandidate, HandoverSource::Active)
    } else {
        (HandoverSource::Active, HandoverSource::StagedCandidate)
    };
    match read(first).await {
        Ok(Some(state)) => return Ok(Some((first, state))),
        Ok(None) => {}
        Err(RolloverError::Connect(error)) if error.is_retryable() => {}
        Err(error) => return Err(error),
    }
    Ok(read(fallback).await?.map(|state| (fallback, state)))
}

fn can_defer_staged_probe(
    source: HandoverSource,
    error: &RolloverError,
    offer_expired: bool,
) -> bool {
    matches!(source, HandoverSource::Active)
        && (is_pre_probe_unavailable(error)
            // Staged probing checks expiry before transmitting the challenge.
            || (offer_expired && matches!(error, RolloverError::Expired)))
}

fn can_defer_active_read(error: &RolloverError, active_confirmed_or_genesis: bool) -> bool {
    active_confirmed_or_genesis && is_pre_probe_unavailable(error)
}

fn is_pre_probe_unavailable(error: &RolloverError) -> bool {
    matches!(error, RolloverError::Connect(failure) if failure.is_retryable()
        && matches!(failure.stage(), ConnectStage::Dial | ConnectStage::NodeHandshake))
}

fn retry_background_synchronization(error: &RolloverError) -> bool {
    // The durable plan already fences the predecessor. Each attempt can
    // freshly prove the same terminal candidate while the watcher is held.
    matches!(error, RolloverError::RecoveryPending) || is_pre_probe_unavailable(error)
}

fn local_budget_interrupted(error: &RolloverError) -> bool {
    matches!(error, RolloverError::Connect(failure)
        if failure.stage() == ConnectStage::Configuration
            && matches!(failure.kind(), ConnectFailureKind::Timeout | ConnectFailureKind::Cancelled))
}

fn fence_after_synchronization_error(
    armed: bool,
    error: &RolloverError,
    caller_cancelled: bool,
) -> bool {
    // A caller can stop an isolated read without affecting its siblings.
    // Once recovery or a transition is in progress, shutdown still fences it.
    let cancelled_read = caller_cancelled
        && matches!(error, RolloverError::Connect(failure)
            if failure.kind() == ConnectFailureKind::Cancelled);
    armed || (!local_budget_interrupted(error) && !cancelled_read)
}

fn recovery_completion_error(awaiting_final_proof: bool, error: RolloverError) -> RolloverError {
    if awaiting_final_proof && local_budget_interrupted(&error) {
        // The plan is durable and still fences the predecessor even when
        // the caller's budget drops the final proof future.
        return RolloverError::RecoveryPending;
    }
    error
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

pub(crate) fn retain(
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
        if snapshot.pending().is_some() || snapshot.is_recovering() {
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
        drain_until_ms: snapshot.committed_drain_until_ms,
    }
}

/// Tell the host that this client follows signed rotations. It grants nothing
/// and the host never acknowledges it. The cached channel key contains the
/// features, so acquiring and retiring must transform them identically.
fn announce(channel: ClientChannel, options: &mut ConnectOptions) {
    if channel == ClientChannel::Session
        && !crate::conn::wake::requested(options)
        && !options.features.iter().any(|name| name == ROTATION_FEATURE)
    {
        options.features.push(ROTATION_FEATURE.to_owned());
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn only_an_ordinary_session_announces_the_rotation_feature_once() {
        use harw_protocol::session_wire::features::DOD_WAKE_V1;

        let announced = |channel, names: &[&str]| {
            let mut options = ConnectOptions::new("test");
            options.features = names.iter().map(|name| (*name).to_owned()).collect();
            announce(channel, &mut options);
            announce(channel, &mut options);
            options.features
        };
        assert_eq!(
            announced(ClientChannel::Session, &["other"]),
            ["other", ROTATION_FEATURE]
        );
        assert_eq!(
            announced(ClientChannel::Session, &[ROTATION_FEATURE]),
            [ROTATION_FEATURE]
        );
        assert_eq!(
            announced(ClientChannel::Session, &[DOD_WAKE_V1]),
            [DOD_WAKE_V1]
        );
        for channel in [
            ClientChannel::Files,
            ClientChannel::Dod,
            ClientChannel::Assistant,
            ClientChannel::Endpoint,
        ] {
            assert_eq!(announced(channel, &["other"]), ["other"]);
        }
    }

    #[test]
    fn a_poll_covers_waiting_channels_only_for_its_retained_checkpoint() {
        let requested_at = Instant::now();
        let completed_at = requested_at + Duration::from_secs(1);
        let checkpoint = PinCheckpoint::from_retained_bytes([1; 64]);
        let mut workflow = Workflow {
            retained: checkpoint,
            confirmed: None,
            synchronized: Some(CompletedSynchronization {
                completed_at,
                checkpoint,
                network: NonZeroU64::MIN,
            }),
        };
        assert!(workflow.completed_since(requested_at).is_some());
        assert!(
            workflow
                .completed_since(completed_at + Duration::from_nanos(1))
                .is_none()
        );
        workflow.retained = PinCheckpoint::from_retained_bytes([2; 64]);
        assert!(workflow.completed_since(requested_at).is_none());
    }

    #[cfg(all(unix, feature = "onion-vpn"))]
    fn mounted_channel_fixture() -> std::result::Result<
        (
            tempfile::TempDir,
            MountedRollover,
            aws_lc_rs::signature::PqdsaKeyPair,
        ),
        Box<dyn std::error::Error>,
    > {
        use crate::rollover::tests::fixture;
        use crate::{OnionConnectBudgets, PlatformRolloverCarrier};
        use harw_node_transport::{
            LocalNode, NodeIdentity, NodeSigner, PinnedPeers, SignFuture, SignerError,
        };

        struct NoNetworkSigner;
        impl NodeSigner for NoNetworkSigner {
            fn sign<'a>(&'a self, _: &'a [u8]) -> SignFuture<'a> {
                Box::pin(async { Err(SignerError::new("no network in the test")) })
            }
        }

        #[derive(Default)]
        struct TestFloor(std::sync::Mutex<Option<PinCheckpoint>>);
        impl CheckpointOwner for TestFloor {
            fn current(&self, _: &RouteScope) -> Result<Option<PinCheckpoint>> {
                self.0
                    .lock()
                    .map(|floor| *floor)
                    .map_err(|_| RolloverError::Checkpoint)
            }

            fn compare_and_set(
                &self,
                _: &RouteScope,
                expected: Option<PinCheckpoint>,
                next: PinCheckpoint,
            ) -> Result<()> {
                let mut floor = self.0.lock().map_err(|_| RolloverError::Checkpoint)?;
                if *floor != expected {
                    return Err(RolloverError::Checkpoint);
                }
                *floor = Some(next);
                Ok(())
            }
        }

        let (enrollment, signer) = fixture()?;
        let local = LocalNode::new(
            NodeIdentity {
                node_id: NodeId::try_from_str(&enrollment.scope().recipient_node)?,
                public_key: enrollment.recipient_key.clone(),
                key_ref: "fixture".into(),
            },
            Arc::new(NoNetworkSigner),
        );
        let mut peers = PinnedPeers::new();
        peers.pin(enrollment.peer.clone(), enrollment.remote_key.clone())?;
        let directory = tempfile::tempdir()?;
        let (_, mounted) = PlatformRolloverCarrier::mount(
            &directory.path().join("rollover"),
            enrollment,
            Arc::new(TestFloor::default()),
            PinMount::ProvisionIfAbsent,
            local,
            Arc::new(peers),
            Default::default(),
            OnionConnectBudgets::default(),
        )?;
        Ok((directory, mounted, signer))
    }

    #[cfg(all(unix, feature = "onion-vpn"))]
    #[tokio::test]
    async fn concurrent_channel_opens_share_the_overlapping_control_poll()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::task::{Context, Waker};

        let (_directory, mounted, _) = mounted_channel_fixture()?;
        let mut workflow = mounted.workflow.lock().await;
        let cancellation = ConnectCancellation::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut first = mounted.synchronize_channel_before(deadline, &cancellation);
        let mut second = mounted.synchronize_channel_before(deadline, &cancellation);
        {
            let mut context = Context::from_waker(Waker::noop());
            assert!(first.as_mut().poll(&mut context).is_pending());
            assert!(second.as_mut().poll(&mut context).is_pending());
        }

        // Model the completed verified poll the waiters overlapped. There
        // is no network transport in this fixture for a redundant poll.
        let completed_at = Instant::now();
        workflow.synchronized = Some(CompletedSynchronization {
            completed_at,
            checkpoint: workflow.retained,
            network: mounted.carrier.network_generation(),
        });
        drop(workflow);
        tokio::try_join!(first, second)?;
        assert_eq!(
            mounted
                .workflow
                .lock()
                .await
                .synchronized
                .map(|done| done.completed_at),
            Some(completed_at),
        );
        Ok(())
    }

    #[cfg(all(unix, feature = "onion-vpn"))]
    #[tokio::test]
    async fn a_slow_channel_does_not_hold_the_pin_workflow()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::rollover::tests::{signed_abort, signed_offer};

        let (_directory, mounted, signer) = mounted_channel_fixture()?;
        let original = mounted.store.current()?;
        let offer = signed_offer(
            mounted.store.enrollment(),
            &original,
            2,
            "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443",
            &signer,
        )?;
        let abort = signed_abort(&offer, &signer)?;
        let chain = [(offer, abort)];
        let cancellation = ConnectCancellation::new();
        let started = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let slow = mounted.acquire_verified(deadline, &cancellation, async {
            started.notify_one();
            release.notified().await;
            Ok(())
        });
        let independent = async {
            let result = async {
                let short = Instant::now() + Duration::from_secs(1);
                by_deadline(short, &cancellation, async {
                    started.notified().await;
                    Ok(())
                })
                .await?;
                mounted
                    .acquire_verified(short, &cancellation, async { Ok(()) })
                    .await?;
                mounted
                    .recover_from_chain(&chain, short, &cancellation)
                    .await
            }
            .await;
            release.notify_one();
            result
        };
        let (slow, independent) = tokio::join!(slow, independent);
        assert_eq!(independent?.phase, RolloverPhase::Aborted);
        assert!(matches!(slow, Err(RolloverError::Stale)));
        mounted
            .acquire_verified(deadline, &cancellation, async { Ok(()) })
            .await?;
        Ok(())
    }

    #[test]
    fn budget_interrupt_only_reports_a_durable_plan_while_awaiting_proof() {
        for kind in [ConnectFailureKind::Timeout, ConnectFailureKind::Cancelled] {
            let interrupted = || ConnectFailure::new(ConnectStage::Configuration, kind).into();
            assert!(matches!(
                recovery_completion_error(true, interrupted()),
                RolloverError::RecoveryPending
            ));
            assert!(matches!(
                recovery_completion_error(false, interrupted()),
                RolloverError::Connect(failure) if failure.kind() == kind
            ));
        }
        assert!(matches!(
            recovery_completion_error(true, RolloverError::Signature),
            RolloverError::Signature
        ));
        let probe_timeout =
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Timeout).into();
        assert!(!local_budget_interrupted(&probe_timeout));
    }

    #[test]
    fn cancelled_read_preserves_siblings_but_a_hard_error_still_fences() {
        let cancelled =
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Cancelled).into();
        assert!(!fence_after_synchronization_error(false, &cancelled, true));
        assert!(fence_after_synchronization_error(true, &cancelled, true));
        assert!(fence_after_synchronization_error(false, &cancelled, false));
        assert!(fence_after_synchronization_error(
            false,
            &RolloverError::Signature,
            true,
        ));
    }

    #[test]
    fn watcher_retries_a_durable_recovery_plan_and_pre_request_failures() {
        assert!(retry_background_synchronization(
            &RolloverError::RecoveryPending
        ));
        let unreachable = ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Timeout);
        assert!(retry_background_synchronization(&unreachable.into()));
        let cancelled = ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Cancelled);
        let control_timeout =
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Timeout);
        for error in [
            cancelled.into(),
            control_timeout.into(),
            RolloverError::Signature,
            RolloverError::Checkpoint,
            RolloverError::OutcomeUncertain,
        ] {
            assert!(!retry_background_synchronization(&error));
        }
    }

    #[test]
    fn only_active_offer_can_defer_pre_probe_reachability_failure() {
        for stage in [ConnectStage::Dial, ConnectStage::NodeHandshake] {
            for kind in [ConnectFailureKind::Unavailable, ConnectFailureKind::Timeout] {
                let error = ConnectFailure::new(stage, kind).into();
                assert!(can_defer_staged_probe(
                    HandoverSource::Active,
                    &error,
                    false
                ));
                assert!(!can_defer_staged_probe(
                    HandoverSource::StagedCandidate,
                    &error,
                    false
                ));
            }
        }
        for (stage, kind) in [
            (ConnectStage::RolloverProbe, ConnectFailureKind::Timeout),
            (ConnectStage::NodeHandshake, ConnectFailureKind::PinMismatch),
            (
                ConnectStage::NodeHandshake,
                ConnectFailureKind::AuthorityDenied,
            ),
            (ConnectStage::Dial, ConnectFailureKind::Cancelled),
        ] {
            let error = ConnectFailure::new(stage, kind).into();
            assert!(!can_defer_staged_probe(
                HandoverSource::Active,
                &error,
                false
            ));
        }
        assert!(!can_defer_staged_probe(
            HandoverSource::Active,
            &RolloverError::Probe,
            true
        ));
        assert!(!can_defer_staged_probe(
            HandoverSource::Active,
            &RolloverError::Expired,
            false
        ));
        assert!(can_defer_staged_probe(
            HandoverSource::Active,
            &RolloverError::Expired,
            true
        ));
        assert!(!can_defer_staged_probe(
            HandoverSource::StagedCandidate,
            &RolloverError::Expired,
            true,
        ));
    }

    #[test]
    fn active_poll_defers_only_before_request_and_with_confirmed_authority() {
        let unreachable =
            ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Timeout).into();
        assert!(can_defer_active_read(&unreachable, true));
        assert!(!can_defer_active_read(&unreachable, false));
        for (stage, kind) in [
            (ConnectStage::RolloverProbe, ConnectFailureKind::Timeout),
            (ConnectStage::NodeHandshake, ConnectFailureKind::PinMismatch),
            (
                ConnectStage::NodeHandshake,
                ConnectFailureKind::AuthorityDenied,
            ),
            (ConnectStage::Dial, ConnectFailureKind::Cancelled),
        ] {
            assert!(!can_defer_active_read(
                &ConnectFailure::new(stage, kind).into(),
                true
            ));
        }
        assert!(!can_defer_active_read(&RolloverError::Signature, true));
    }

    #[tokio::test]
    async fn staged_restart_reads_candidate_first_and_keeps_fallback_bounded() {
        use std::future::ready;

        let mut routes = Vec::new();
        let result = read_staged_handover(true, |source| {
            routes.push(source);
            ready(match source {
                HandoverSource::StagedCandidate => Err(RolloverError::Signature),
                HandoverSource::Active => Ok(None),
            })
        })
        .await;
        assert!(matches!(result, Err(RolloverError::Signature)));
        assert!(matches!(
            routes.as_slice(),
            [HandoverSource::StagedCandidate]
        ));

        for (stage, kind) in [
            (ConnectStage::Dial, ConnectFailureKind::Timeout),
            (ConnectStage::RolloverProbe, ConnectFailureKind::Unavailable),
        ] {
            for predecessor_unconfirmed in [false, true] {
                routes.clear();
                let result = read_staged_handover(predecessor_unconfirmed, |source| {
                    routes.push(source);
                    ready(if routes.len() == 1 {
                        Err(ConnectFailure::new(stage, kind).into())
                    } else {
                        Ok(None)
                    })
                })
                .await;
                assert!(matches!(result, Ok(None)));
                assert!(match predecessor_unconfirmed {
                    true => matches!(
                        routes.as_slice(),
                        [HandoverSource::StagedCandidate, HandoverSource::Active]
                    ),
                    false => matches!(
                        routes.as_slice(),
                        [HandoverSource::Active, HandoverSource::StagedCandidate]
                    ),
                });
            }
        }
    }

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
