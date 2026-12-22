use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::LocalNode;
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ClientChannel};
use harw_protocol::onion_rollover::{RolloverPlane, RouteScope};
use harw_session_remote::{
    ChannelLiveness, ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions,
    ConnectStage, ConnectionProfile, OnionConnectBudgets, PlatformOnionNetwork,
    PlatformRolloverCarrier, RemoteConnection,
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MountedRollover, PinCheckpoint,
        PinMount, RecoveryBundle, RolloverEnrollment, RolloverError,
    },
};
use serde::Deserialize;
use tokio::time::Instant;

use super::{Dialer, ONION_BOOTSTRAP_TIMEOUT, ONION_DIAL_TIMEOUT, ONION_HANDSHAKE_TIMEOUT, lock};
use crate::core::internal;
use crate::{MobileCore, MobileError, ServerProfile, identity::ValidatedProfile};

const DOCUMENT_BYTES: usize = 16 * 1024;
const MAX_MANAGED_PROFILES: usize = 16;
const RECOVERY_BUDGET: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileOnionRolloverReview {
    pub profile_key: String,
    pub role_key: String,
    pub service: String,
    pub deployment: String,
    pub tenant: String,
    pub node: String,
    pub recipient: String,
    pub genesis_locator: String,
    pub authority_id: String,
    pub authority_version: u32,
    pub authority_fingerprint: String,
    pub enrollment_revision: u64,
    pub policy_revision: u64,
    #[uniffi(default = 1)]
    pub genesis_generation: u64,
    #[uniffi(default = 1)]
    pub genesis_high_water: u64,
}

#[derive(Clone, Debug, thiserror::Error, uniffi::Error)]
pub enum MobileOnionRolloverStorageError {
    #[error("the platform rollback floor is unavailable")]
    Unavailable,
}

/// The platform owns durable, independently retained checkpoint markers.
/// Bytes are public checkpoint commitments and cannot authorize a rollover.
#[uniffi::export(with_foreign)]
pub trait MobileOnionRolloverCheckpointStore: Send + Sync {
    fn current(&self, role_key: String)
    -> Result<Option<Vec<u8>>, MobileOnionRolloverStorageError>;
    fn compare_and_set(
        &self,
        role_key: String,
        expected: Option<Vec<u8>>,
        next: Vec<u8>,
    ) -> Result<(), MobileOnionRolloverStorageError>;
}

impl From<uniffi::UnexpectedUniFFICallbackError> for MobileOnionRolloverStorageError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unavailable
    }
}

struct Checkpoints {
    scope: RouteScope,
    role_key: String,
    owner: Arc<dyn MobileOnionRolloverCheckpointStore>,
}

impl CheckpointOwner for Checkpoints {
    fn current(&self, scope: &RouteScope) -> Result<Option<PinCheckpoint>, RolloverError> {
        if scope != &self.scope {
            return Err(RolloverError::Scope);
        }
        self.owner
            .current(self.role_key.clone())
            .map_err(|_| RolloverError::Checkpoint)?
            .map(|value| {
                let bytes = value.try_into().map_err(|_| RolloverError::Checkpoint)?;
                Ok(PinCheckpoint::from_retained_bytes(bytes))
            })
            .transpose()
    }

    fn compare_and_set(
        &self,
        scope: &RouteScope,
        expected: Option<PinCheckpoint>,
        next: PinCheckpoint,
    ) -> Result<(), RolloverError> {
        if scope != &self.scope {
            return Err(RolloverError::Scope);
        }
        self.owner
            .compare_and_set(
                self.role_key.clone(),
                expected.map(|value| value.retained_bytes().to_vec()),
                next.retained_bytes().to_vec(),
            )
            .map_err(|_| RolloverError::Checkpoint)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicRole {
    version: u16,
    genesis_locator: String,
    #[serde(default = "first_generation")]
    genesis_generation: u64,
    #[serde(default)]
    genesis_high_water: Option<u64>,
    scope: RouteScope,
    authority_public_key_hex: String,
}

fn first_generation() -> u64 {
    LocatorGeneration::FIRST.get()
}

struct Reviewed {
    review: MobileOnionRolloverReview,
    enrollment: RolloverEnrollment,
}

#[uniffi::export]
impl MobileCore {
    /// Public storage binding of this exact imported profile and enrolled phone.
    pub fn onion_rollover_profile_key(
        &self,
        profile: ServerProfile,
    ) -> Result<Option<String>, MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        Ok(profile_key(&profile, &self.local))
    }

    /// Validate a separately delivered public LocatorAuthority role for review.
    /// No route, file, key, checkpoint or profile is changed.
    pub fn review_onion_rollover(
        &self,
        profile: ServerProfile,
        public_role: String,
    ) -> Result<MobileOnionRolloverReview, MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        review(&profile, &self.local, &public_role).map(|result| result.review)
    }

    /// Load an already reviewed role using the platform's independent floor.
    /// Permission to initialize a local journal is supplied only by its local owner.
    pub fn mount_onion_rollover(
        &self,
        profile: ServerProfile,
        public_role: String,
        expected_role_key: String,
        journal: String,
        checkpoint: Arc<dyn MobileOnionRolloverCheckpointStore>,
        provision: bool,
    ) -> Result<(), MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        let reviewed = review(&profile, &self.local, &public_role)?;
        if reviewed.review.role_key != expected_role_key {
            return Err(invalid_role());
        }
        let selected_profile = reviewed.review.profile_key.clone();
        let mounted = self.shared.dialer.mount_rollover(
            &profile,
            self.local.clone(),
            reviewed,
            Path::new(&journal),
            checkpoint,
            provision,
        )?;
        if mounted {
            let mut state = self.shared.state();
            if state
                .profile
                .as_ref()
                .and_then(|profile| profile_key(profile, &self.local))
                .as_deref()
                == Some(selected_profile.as_str())
                && state.run.is_some()
            {
                state.stop("The Onion rollover enrollment changed");
                state.phase = crate::ConnectionPhase::Disconnected;
                state.detail = None;
                state.retryable_failure = false;
                state.next_retry_at_ms = None;
                self.shared.notify_link(&state);
            }
        }
        Ok(())
    }

    /// Recover one already mounted enrollment using caller-supplied signed history.
    /// Success returns the active locator generation after the normal carrier proof.
    pub async fn recover_onion_rollover(
        &self,
        profile: ServerProfile,
        expected_role_key: String,
        signed_bundle: Vec<u8>,
    ) -> Result<u64, MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        let dialer = self.shared.dialer.clone();
        let managed = dialer
            .managed_for(&profile, &self.local)
            .filter(|managed| managed.role == expected_role_key)
            .ok_or_else(|| MobileError::Denied {
                detail: "Onion recovery requires this profile's enrolled rollover role.".into(),
            })?;
        let bundle =
            RecoveryBundle::from_json(&signed_bundle).map_err(|_| MobileError::Denied {
                detail: "Invalid Onion recovery bundle.".into(),
            })?;
        let shared = self.shared.clone();
        let route_epoch = {
            let state = shared.state();
            if state.run.is_some() {
                return Err(recovery_failed());
            }
            state.route_policy_epoch
        };
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| internal("Runtime stopped"))?;
        let work = runtime.spawn(async move {
            let deadline = Instant::now() + RECOVERY_BUDGET;
            let lifetime = dialer
                .bind_managed(&profile, &managed)
                .map_err(|_| recovery_failed())?;
            {
                let state = shared.state();
                if lifetime.is_retired()
                    || state.route_policy_epoch != route_epoch
                    || state.run.is_some()
                {
                    return Err(recovery_failed());
                }
            }
            let cancellation = ConnectCancellation::new();
            let _retire = cancellation.clone().drop_guard();
            let result = tokio::select! {
                biased;
                () = lifetime.retired() => return Err(recovery_failed()),
                result = managed.owner.recover_from_chain(
                    bundle.transitions(), deadline, &cancellation,
                ) => result,
            };
            let state = shared.state();
            if lifetime.is_retired()
                || state.route_policy_epoch != route_epoch
                || state.run.is_some()
            {
                return Err(recovery_failed());
            }
            let status = result.map_err(recovery_operation_failure)?;
            Ok(status.active_generation.get())
        });
        tokio_util::task::AbortOnDropHandle::new(work)
            .await
            .map_err(|_| internal("Onion recovery task stopped"))?
    }
}

fn recovery_operation_failure(error: RolloverError) -> MobileError {
    match error {
        RolloverError::RecoveryPending => MobileError::Transport {
            detail: "The signed recovery plan is saved. The final Onion route still needs to prove it is active. Retry with this bundle or a newer signed bundle."
                .into(),
        },
        _ => recovery_failed(),
    }
}

fn recovery_failed() -> MobileError {
    MobileError::Connect {
        detail: "Onion recovery could not verify the signed history, device checkpoint, or current route."
            .into(),
    }
}

fn mount_failed() -> MobileError {
    MobileError::Connect {
        detail: "Cannot verify the persisted Onion rollover role and device checkpoint".into(),
    }
}

fn invalid_role() -> MobileError {
    MobileError::InvalidProfile {
        detail:
            "The public Onion rollover role does not match this enrolled phone and server profile."
                .into(),
    }
}

pub(super) fn profile_key(profile: &ValidatedProfile, local: &LocalNode) -> Option<String> {
    let locator = profile.onion.as_ref()?;
    let key = hex::decode(&profile.profile.server_public_key_hex).ok()?;
    let locator = locator.to_string();
    let mut hasher = blake3::Hasher::new_derive_key("harw/mobile/onion-rollover-profile/v1");
    for part in [
        local.identity.node_id.as_str().as_bytes(),
        local.identity.public_key.as_slice(),
        profile.expected_node.as_str().as_bytes(),
        key.as_slice(),
        locator.as_bytes(),
    ] {
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    Some(hasher.finalize().to_hex().to_string())
}

fn review(
    profile: &ValidatedProfile,
    local: &LocalNode,
    document: &str,
) -> Result<Reviewed, MobileError> {
    if document.len() > DOCUMENT_BYTES {
        return Err(invalid_role());
    }
    let public: PublicRole = serde_json::from_str(document).map_err(|_| invalid_role())?;
    let scope = public.scope;
    let genesis = profile.onion.as_ref().ok_or_else(invalid_role)?;
    if public.version != 1
        || genesis.to_string() != public.genesis_locator
        || scope.service != CLIENT_ONION_SERVICE
        || scope.plane != RolloverPlane::Client
    {
        return Err(invalid_role());
    }
    let key = hex::decode(&public.authority_public_key_hex).map_err(|_| invalid_role())?;
    let authority_fingerprint = blake3::hash(&key);
    let authority = LocatorAuthority::from_trusted_key(
        scope.authority_id.clone(),
        scope.authority_version,
        key,
    )
    .map_err(|_| invalid_role())?;
    let pinned = ConnectionProfile::from_json(&serde_json::json!({
        "version": 1, "label": "Android Onion", "server_node_id": profile.expected_node.as_str(),
        "server_public_key_hex": &profile.profile.server_public_key_hex, "onion": &public.genesis_locator,
    }).to_string()).map_err(|_| invalid_role())?;
    let generation =
        LocatorGeneration::new(public.genesis_generation).map_err(|_| invalid_role())?;
    let high_water = LocatorGeneration::new(public.genesis_high_water.unwrap_or(generation.get()))
        .map_err(|_| invalid_role())?;
    if high_water.get() < generation.get() {
        return Err(invalid_role());
    }
    let enrollment = RolloverEnrollment::from_trusted_profile_at_floor(
        scope.clone(),
        &pinned,
        &local.identity,
        authority,
        generation,
        high_water,
        generation,
    )
    .map_err(|_| invalid_role())?;

    let profile_key = profile_key(profile, local).ok_or_else(invalid_role)?;
    let mut role = blake3::Hasher::new_derive_key("harw/mobile/onion-rollover-role/v1");
    role.update(profile_key.as_bytes());
    role.update(&scope.commitment().map_err(|_| invalid_role())?);
    role.update(authority_fingerprint.as_bytes());
    // Beta 78 and earlier enrolled generation one with exactly the original
    // role digest. A later fresh enrollment must never reuse that floor.
    if generation != LocatorGeneration::FIRST {
        role.update(b"/genesis-generation/");
        role.update(&generation.get().to_be_bytes());
    }
    // A signed abort spends a reservation without replacing the locator.
    // Bind that higher floor to new enrollments without rekeying old ones.
    if high_water != generation {
        role.update(b"/genesis-high-water/");
        role.update(&high_water.get().to_be_bytes());
    }
    let review = MobileOnionRolloverReview {
        profile_key,
        role_key: role.finalize().to_hex().to_string(),
        service: scope.service,
        deployment: scope.deployment,
        tenant: scope.tenant,
        node: scope.node,
        recipient: scope.recipient_node,
        genesis_locator: public.genesis_locator,
        genesis_generation: generation.get(),
        genesis_high_water: high_water.get(),
        authority_id: scope.authority_id,
        authority_version: scope.authority_version,
        authority_fingerprint: authority_fingerprint.to_hex().to_string(),
        enrollment_revision: scope.enrollment_revision,
        policy_revision: scope.policy_revision,
    };
    Ok(Reviewed { review, enrollment })
}

pub(in crate::core) struct ProfileRollover {
    role: String,
    journal: PathBuf,
    checkpoints: Arc<Checkpoints>,
    carrier: PlatformRolloverCarrier,
    pub(in crate::core) owner: Arc<MountedRollover>,
}

impl Dialer {
    fn mount_rollover(
        &self,
        profile: &ValidatedProfile,
        local: LocalNode,
        reviewed: Reviewed,
        journal: &Path,
        checkpoint: Arc<dyn MobileOnionRolloverCheckpointStore>,
        provision: bool,
    ) -> Result<bool, MobileError> {
        let scope = reviewed.enrollment.scope();
        let checkpoint = Arc::new(Checkpoints {
            scope: scope.clone(),
            role_key: reviewed.review.role_key.clone(),
            owner: checkpoint,
        });
        let mut mounted = lock(&self.inner.managed);
        if let Some(previous) = mounted.get(&reviewed.review.profile_key) {
            if previous.role != reviewed.review.role_key || previous.journal.as_path() != journal {
                return Err(invalid_role());
            }
            // A cached mount is still bound to the original platform owner.
            // Rechecking it also catches a lost Keystore floor on reconnect.
            let retained = previous
                .checkpoints
                .current(scope)
                .map_err(|_| mount_failed())?;
            if retained.is_none()
                || checkpoint.current(scope).map_err(|_| mount_failed())? != retained
            {
                return Err(mount_failed());
            }
            return Ok(false);
        }
        if mounted.len() >= MAX_MANAGED_PROFILES {
            return Err(MobileError::Busy {
                detail: "Too many active Onion rollover profiles".into(),
            });
        }
        let (carrier, owner) = PlatformRolloverCarrier::mount(
            journal,
            reviewed.enrollment,
            checkpoint.clone(),
            if provision {
                PinMount::ProvisionIfAbsent
            } else {
                PinMount::ReconcileExisting
            },
            local,
            Arc::new(profile.verifier.clone()),
            self.inner.managed_channels.clone(),
            OnionConnectBudgets {
                bootstrap: ONION_BOOTSTRAP_TIMEOUT,
                dial: ONION_DIAL_TIMEOUT,
                node_handshake: ONION_HANDSHAKE_TIMEOUT,
            },
        )
        .map_err(|_| mount_failed())?;
        mounted.insert(
            reviewed.review.profile_key,
            Arc::new(ProfileRollover {
                role: reviewed.review.role_key,
                journal: journal.to_path_buf(),
                checkpoints: checkpoint,
                carrier,
                owner: Arc::new(owner),
            }),
        );
        Ok(true)
    }

    pub(in crate::core) fn managed_for(
        &self,
        profile: &ValidatedProfile,
        local: &LocalNode,
    ) -> Option<Arc<ProfileRollover>> {
        let key = profile_key(profile, local)?;
        lock(&self.inner.managed).get(&key).cloned()
    }

    pub(in crate::core) fn bind_managed(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
    ) -> Result<ChannelLiveness, ConnectFailure> {
        let mut epoch = lock(&self.inner.managed_network);
        let route = crate::android_vpn_jni::hub_route(anchor).map_err(|_| {
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Unavailable)
        })?;
        if epoch
            .owner
            .as_ref()
            .is_some_and(ConnectCancellation::is_cancelled)
        {
            self.advance_managed_network(&mut epoch);
        }
        let protected = route.client;
        let network = match protected {
            Some(client) => PlatformOnionNetwork::Protected(client),
            None => PlatformOnionNetwork::Physical(self.tor_client().map_err(|_| {
                ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Unavailable)
            })?),
        };
        epoch.owner = Some(route.lifetime);
        let lifetime = ChannelLiveness::new(epoch.network.clone(), epoch.owner.clone());
        managed
            .carrier
            .bind(
                self.inner.managed_channels.network_generation(),
                network,
                lifetime.clone(),
            )
            .map_err(rollover_failure)?;
        Ok(lifetime)
    }

    /// Reuse only the binding held by established managed Chat. An explicit
    /// status request must not start Arti, rebind VPN, or advance Chat's epoch.
    pub(in crate::core) fn managed_owner_status_route(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
    ) -> Result<(ConnectionProfile, ChannelLiveness), ConnectFailure> {
        let pinned = serde_json::to_string(&anchor.profile)
            .ok()
            .and_then(|json| ConnectionProfile::from_json(&json).ok())
            .filter(|profile| {
                profile.owner_status_hub().is_some() && managed.owner.matches_profile(profile)
            })
            .ok_or_else(|| {
                ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::PinMismatch)
            })?;
        let epoch = lock(&self.inner.managed_network);
        let vpn = crate::android_vpn_jni::hub_route(anchor).map_err(|_| route_retired())?;
        let owner = epoch.owner.clone().ok_or_else(route_retired)?;
        let lifetime = ChannelLiveness::new(epoch.network.clone(), Some(owner));
        if lifetime.is_retired() || vpn.lifetime.is_cancelled() {
            return Err(route_retired());
        }
        Ok((pinned, lifetime))
    }

    fn advance_managed_network(&self, epoch: &mut ManagedNetwork) {
        epoch.network.cancel();
        if let Some(next) = self
            .inner
            .managed_channels
            .network_generation()
            .checked_add(1)
            && self.inner.managed_channels.advance_network(next).is_ok()
        {
            epoch.network = ConnectCancellation::new();
        }
    }

    pub(in crate::core) fn retire_managed_network(&self) {
        self.advance_managed_network(&mut lock(&self.inner.managed_network));
    }

    pub(super) async fn connect_managed_session(
        &self,
        anchor: &ValidatedProfile,
        managed: &Arc<ProfileRollover>,
        options: ConnectOptions,
    ) -> Result<super::super::Backend, harw_session_remote::RemoteError> {
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let connection = self
            .acquire_managed(
                anchor,
                managed,
                ClientChannel::Session,
                b"android-session",
                options,
                RECOVERY_BUDGET,
                &cancellation,
                None,
            )
            .await
            .map_err(session_failure)?;
        let dialer = self.clone();
        let profile = anchor.clone();
        let managed = Arc::clone(managed);
        let (network, lifetime) = {
            let epoch = lock(&dialer.inner.managed_network);
            let owner = epoch
                .owner
                .clone()
                .ok_or_else(|| session_failure(route_retired()))?;
            (
                dialer.inner.managed_channels.network_generation(),
                ChannelLiveness::new(epoch.network.clone(), Some(owner)),
            )
        };
        if lifetime.is_retired() {
            return Err(session_failure(route_retired()));
        }
        let port = harw_session_remote::RemotePort::from_rollover_session(
            connection,
            managed.owner.clone(),
        )
        .with_managed_domains(move |channel, scope, options, deadline, cancel| {
            let dialer = dialer.clone();
            let profile = profile.clone();
            let managed = managed.clone();
            let lifetime = lifetime.clone();
            async move {
                if lifetime.is_retired()
                    || network != dialer.inner.managed_channels.network_generation()
                {
                    return Err(route_retired());
                }
                let optional = dialer.auxiliary_onion_route(&profile)?.lifetime;
                // Chat already synchronized the publication and monitors
                // handover. Recheck its durable pin and retained floor on
                // use without an additional Tor control dial per chunk.
                let purpose = scope.to_be_bytes();
                let visit = managed
                    .owner
                    .acquire_channel(channel, &purpose, options, deadline, &cancel);
                let visit = tokio::select! {
                    biased;
                    () = optional.retired() => return Err(route_retired()),
                    visit = on_bound_route(&lifetime, &cancel, deadline, visit) => visit?,
                };
                if optional.is_retired()
                    || lifetime.is_retired()
                    || network != dialer.inner.managed_channels.network_generation()
                {
                    return Err(route_retired());
                }
                Ok(visit)
            }
        });
        Ok(super::super::Backend::remote_managed(port))
    }

    pub(super) async fn connect_managed_assistant(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantPresentationConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_presentation(deadline, cancellation),
        )
        .await
    }

    pub(super) async fn connect_managed_assistant_history(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantHistoryConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_history(deadline, cancellation),
        )
        .await
    }

    pub(super) async fn connect_managed_assistant_conversation(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantConversationConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_conversation(deadline, cancellation),
        )
        .await
    }

    pub(super) async fn connect_managed_assistant_submit_status(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantSubmitStatusConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_submit_status(deadline, cancellation),
        )
        .await
    }

    pub(super) async fn connect_managed_assistant_cycle_start(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantCycleStartConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_cycle_start(deadline, cancellation),
        )
        .await
    }

    pub(super) async fn connect_managed_assistant_activity(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantActivityConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_activity(deadline, cancellation),
        )
        .await
    }
    pub(super) async fn connect_managed_assistant_work_driver(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<harw_session_remote::AssistantWorkDriverConnection, ConnectFailure> {
        let lifetime = self.bind_managed(anchor, managed)?;
        on_bound_route(
            &lifetime,
            cancellation,
            deadline,
            managed
                .owner
                .connect_assistant_work_driver(deadline, cancellation),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::core) async fn acquire_managed(
        &self,
        anchor: &ValidatedProfile,
        managed: &ProfileRollover,
        channel: ClientChannel,
        purpose: &[u8],
        options: ConnectOptions,
        budget: Duration,
        cancellation: &ConnectCancellation,
        lease: Option<&mut super::DodChannelLease>,
    ) -> Result<Arc<RemoteConnection>, ConnectFailure> {
        let optional = if channel == ClientChannel::Session {
            None
        } else {
            Some(self.auxiliary_onion_route(anchor)?.lifetime)
        };
        let lifetime = self.bind_managed(anchor, managed)?;
        let deadline = Instant::now() + budget;
        let operation = async {
            managed
                .owner
                .synchronize_channel_before(deadline, cancellation)
                .await?;
            if lifetime.is_retired() {
                return Err(RolloverError::Stale);
            }
            match lease {
                Some(lease) => {
                    managed
                        .owner
                        .acquire_visit(channel, purpose, options, deadline, cancellation, lease)
                        .await
                }
                None => {
                    managed
                        .owner
                        .acquire_channel(channel, purpose, options, deadline, cancellation)
                        .await
                }
            }
        };
        let acquisition = on_bound_route(&lifetime, cancellation, deadline, operation);
        let Some(optional) = optional else {
            return acquisition.await;
        };
        tokio::select! {
            biased;
            () = optional.retired() => Err(route_retired()),
            result = acquisition => {
                if optional.is_retired() {
                    return Err(route_retired());
                }
                result
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ManagedNetwork {
    network: ConnectCancellation,
    owner: Option<ConnectCancellation>,
}

pub(super) async fn on_bound_route<T>(
    lifetime: &ChannelLiveness,
    cancellation: &ConnectCancellation,
    deadline: Instant,
    operation: impl std::future::Future<Output = Result<T, RolloverError>>,
) -> Result<T, ConnectFailure> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(route_retired()),
        () = lifetime.retired() => Err(route_retired()),
        () = tokio::time::sleep_until(deadline) => Err(ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Timeout)),
        result = operation => {
            if lifetime.is_retired() || cancellation.is_cancelled() {
                // This acquisition may have joined a newer route's shared
                // connection. Ignore the result without stopping that stream.
                return Err(route_retired());
            }
            result.map_err(rollover_failure)
        },
    }
}

fn route_retired() -> ConnectFailure {
    ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Cancelled)
}

fn rollover_failure(error: RolloverError) -> ConnectFailure {
    match error {
        RolloverError::Connect(error) => error,
        RolloverError::Stale | RolloverError::Conflict => route_retired(),
        RolloverError::RecoveryPending => {
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Unavailable)
        }
        RolloverError::Scope | RolloverError::Signature | RolloverError::Checkpoint => {
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::PinMismatch)
        }
        RolloverError::Unsupported => ConnectFailure::new(
            ConnectStage::RolloverProbe,
            ConnectFailureKind::UnsupportedRoute,
        ),
        _ => ConnectFailure::new(
            ConnectStage::RolloverProbe,
            ConnectFailureKind::AuthorityDenied,
        ),
    }
}

pub(super) fn session_failure(error: ConnectFailure) -> harw_session_remote::RemoteError {
    use harw_session_remote::RemoteError;
    match error.kind() {
        ConnectFailureKind::PinMismatch => RemoteError::SourceIdentity,
        ConnectFailureKind::AuthorityDenied
        | ConnectFailureKind::AuthorityRevoked
        | ConnectFailureKind::UnsupportedRoute
        | ConnectFailureKind::Configuration
        | ConnectFailureKind::Protocol => RemoteError::State(
            "Managed Onion rollover could not verify the current route or device checkpoint".into(),
        ),
        _ => RemoteError::Connect("Managed Onion route is temporarily unavailable".into()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_node_transport::node_key_fingerprint;

    use super::*;
    use crate::identity::restore_identity;

    #[test]
    fn bundle_import_reports_a_durable_plan_separately_from_failed_verification() {
        assert!(matches!(
            recovery_operation_failure(RolloverError::RecoveryPending),
            MobileError::Transport { detail }
                if detail.contains("plan is saved") && detail.contains("Retry")
        ));
        for error in [
            RolloverError::Checkpoint,
            RolloverError::Scope,
            RolloverError::Signature,
        ] {
            assert!(matches!(
                recovery_operation_failure(error),
                MobileError::Connect { detail } if detail.contains("could not verify")
            ));
        }
    }

    #[tokio::test]
    async fn a_retired_binding_cannot_publish_a_late_acquisition_result()
    -> Result<(), Box<dyn std::error::Error>> {
        let network = ConnectCancellation::new();
        let old_owner = ConnectCancellation::new();
        let replacement_owner = ConnectCancellation::new();
        let old = ChannelLiveness::new(network.clone(), Some(old_owner.clone()));
        let current = ChannelLiveness::new(network, Some(replacement_owner));
        let caller = ConnectCancellation::new();
        let deadline = Instant::now() + Duration::from_secs(3);

        let late = on_bound_route(&old, &caller, deadline, async {
            old_owner.cancel();
            Ok(17)
        })
        .await;
        assert!(matches!(late, Err(error) if error.kind() == ConnectFailureKind::Cancelled));
        assert!(!current.is_retired());
        assert_eq!(
            on_bound_route(&current, &caller, deadline, async { Ok(23) }).await?,
            23
        );

        let started = tokio::sync::Notify::new();
        let waiting = on_bound_route(&current, &caller, deadline, async {
            started.notify_one();
            std::future::pending::<Result<(), RolloverError>>().await
        });
        let (cancelled, ()) = tokio::join!(waiting, async {
            started.notified().await;
            caller.cancel();
        });
        assert!(matches!(cancelled, Err(error) if error.kind() == ConnectFailureKind::Cancelled));
        assert!(!current.is_retired());
        Ok(())
    }

    #[test]
    fn pending_recovery_retries_without_reclassifying_local_authority_failures() {
        let pending = rollover_failure(RolloverError::RecoveryPending);
        assert_eq!(pending.stage(), ConnectStage::RolloverProbe);
        assert!(pending.is_retryable());
        for error in [
            RolloverError::Checkpoint,
            RolloverError::Scope,
            RolloverError::Signature,
        ] {
            assert!(!rollover_failure(error).is_retryable());
        }
    }

    #[derive(Default)]
    struct TestFloor(Mutex<Option<Vec<u8>>>);

    impl MobileOnionRolloverCheckpointStore for TestFloor {
        fn current(&self, _: String) -> Result<Option<Vec<u8>>, MobileOnionRolloverStorageError> {
            Ok(lock(&self.0).clone())
        }

        fn compare_and_set(
            &self,
            _: String,
            expected: Option<Vec<u8>>,
            next: Vec<u8>,
        ) -> Result<(), MobileOnionRolloverStorageError> {
            let mut floor = lock(&self.0);
            if *floor != expected {
                return Err(MobileOnionRolloverStorageError::Unavailable);
            }
            *floor = Some(next);
            Ok(())
        }
    }

    #[test]
    fn public_review_and_recovery_are_bound_to_the_actual_profile_and_enrolled_device()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_, client) = restore_identity(&[11; 32], "phone".into())?;
        let (_, another_phone) = restore_identity(&[12; 32], "other phone".into())?;
        let (_, server) = restore_identity(&[13; 32], "server fixture".into())?;
        let authority = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let genesis = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";
        let profile = ValidatedProfile::new(ServerProfile {
            version: 1,
            label: "fixture".into(),
            endpoint: "192.0.2.1:443".into(),
            server_node_id: server.node_id().to_string(),
            server_public_key_hex: hex::encode(&server.identity.public_key),
            onion: Some(genesis.into()),
            admin_url: None,
            owner_status_hub: None,
        })?;
        let scope = RouteScope {
            deployment: "test".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: server.node_id().to_string(),
            transport_fingerprint: node_key_fingerprint(&server.identity.public_key)
                .ok_or("server pin")?,
            tenant: "tenant".into(),
            recipient_node: client.node_id().to_string(),
            recipient_fingerprint: node_key_fingerprint(&client.identity.public_key)
                .ok_or("phone pin")?,
            enrollment_revision: 10,
            policy_revision: 2,
            authority_id: "locator-authority".into(),
            authority_version: 1,
        };
        let document = |scope: &RouteScope, locator: &str, key: &[u8]| {
            serde_json::json!({
                "version": 1, "scope": scope, "genesis_locator": locator,
                "authority_public_key_hex": hex::encode(key),
            })
            .to_string()
        };
        let public_authority = authority.public_key().as_ref().to_vec();
        let role = document(&scope, genesis, &public_authority);
        let found = review(&profile, &client, &role)?.review;
        assert_eq!(found.genesis_locator, genesis);
        assert_eq!(found.genesis_generation, 1);
        assert_eq!(found.genesis_high_water, 1);
        let mut current_role: serde_json::Value = serde_json::from_str(&role)?;
        current_role["genesis_generation"] = 1.into();
        let explicit = review(&profile, &client, &current_role.to_string())?.review;
        assert_eq!(explicit.role_key, found.role_key);
        current_role["genesis_generation"] = 2.into();
        let next = review(&profile, &client, &current_role.to_string())?.review;
        assert_eq!(next.genesis_generation, 2);
        assert_eq!(next.profile_key, found.profile_key);
        assert_ne!(next.role_key, found.role_key);
        assert_eq!(next.genesis_high_water, 2);
        current_role["genesis_high_water"] = 2.into();
        let same = review(&profile, &client, &current_role.to_string())?.review;
        assert_eq!(same.role_key, next.role_key);
        current_role["genesis_high_water"] = 3.into();
        let aborted = review(&profile, &client, &current_role.to_string())?.review;
        assert_eq!(aborted.genesis_generation, 2);
        assert_eq!(aborted.genesis_high_water, 3);
        assert_ne!(aborted.role_key, next.role_key);
        current_role["genesis_high_water"] = 1.into();
        assert!(review(&profile, &client, &current_role.to_string()).is_err());
        current_role["genesis_generation"] = 0.into();
        assert!(review(&profile, &client, &current_role.to_string()).is_err());
        current_role["genesis_generation"] = serde_json::Value::Null;
        assert!(review(&profile, &client, &current_role.to_string()).is_err());
        assert_eq!(Some(found.profile_key), profile_key(&profile, &client));
        assert!(review(&profile, &another_phone, &role).is_err());
        assert!(
            review(
                &profile,
                &client,
                &document(&scope, &genesis.replace(":443", ":44"), &public_authority)
            )
            .is_err()
        );
        assert!(
            review(
                &profile,
                &client,
                &document(&scope, genesis, &server.identity.public_key)
            )
            .is_err()
        );
        let mut wrong = scope.clone();
        wrong.plane = RolloverPlane::Internal;
        assert!(
            review(
                &profile,
                &client,
                &document(&wrong, genesis, &public_authority)
            )
            .is_err()
        );

        let phone = MobileCore::new(vec![11; 32], "phone".into())?;
        let runtime = phone.runtime.as_ref().ok_or("phone runtime")?;
        let recover = |role_key: String, bundle: Vec<u8>| {
            runtime.block_on(phone.recover_onion_rollover(
                profile.profile.clone(),
                role_key,
                bundle,
            ))
        };
        assert!(matches!(
            recover(found.role_key.clone(), Vec::new()),
            Err(MobileError::Denied { detail }) if detail.contains("enrolled rollover role")
        ));

        let dir = tempfile::tempdir()?;
        let journal = dir.path().join("rollover");
        let floor = Arc::new(TestFloor::default());
        phone.mount_onion_rollover(
            profile.profile.clone(),
            role.clone(),
            found.role_key.clone(),
            journal.to_str().ok_or("journal path")?.to_owned(),
            floor.clone(),
            true,
        )?;
        let retained = floor.current(found.role_key.clone())?;
        assert!(retained.is_some());
        let mount_again = |path: &Path, checkpoints: Arc<TestFloor>| {
            phone.mount_onion_rollover(
                profile.profile.clone(),
                role.clone(),
                found.role_key.clone(),
                path.to_string_lossy().into_owned(),
                checkpoints,
                false,
            )
        };
        mount_again(&journal, floor.clone())?;
        assert!(matches!(
            mount_again(&dir.path().join("other"), floor.clone()),
            Err(MobileError::InvalidProfile { .. })
        ));
        let changed = Arc::new(TestFloor(Mutex::new(Some(vec![0; 64]))));
        assert!(matches!(
            mount_again(&journal, changed),
            Err(MobileError::Connect { .. })
        ));
        let replacement = Arc::new(TestFloor(Mutex::new(retained.clone())));
        *lock(&floor.0) = None;
        assert!(matches!(
            mount_again(&journal, replacement),
            Err(MobileError::Connect { .. })
        ));
        *lock(&floor.0) = retained.clone();
        assert!(matches!(
            recover("wrong role".into(), Vec::new()),
            Err(MobileError::Denied { detail }) if detail.contains("enrolled rollover role")
        ));
        assert!(matches!(
            recover(found.role_key.clone(), Vec::new()),
            Err(MobileError::Denied { detail }) if detail.contains("Invalid Onion recovery bundle")
        ));
        assert_eq!(floor.current(found.role_key)?, retained);
        Ok(())
    }
}
