use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harw_node_transport::LocalNode;
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ClientChannel};
use harw_protocol::onion_rollover::{RecoveryFrames, RolloverPlane, RouteScope};
use harw_session_remote::{
    ChannelLiveness, ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions,
    ConnectStage, ConnectionProfile, OnionConnectBudgets, PlatformOnionNetwork,
    PlatformRolloverCarrier, RemoteConnection,
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MountedRollover, PinCheckpoint,
        PinMount, RecoveryBundle, RolloverEnrollment, RolloverError, RolloverPhase, RolloverStatus,
        RoutePinStore,
    },
};
use serde::Deserialize;
use tokio::time::Instant;

use super::{Dialer, ONION_BOOTSTRAP_TIMEOUT, ONION_DIAL_TIMEOUT, ONION_HANDSHAKE_TIMEOUT, lock};
use crate::core::{internal, now_ms};
use crate::{ConnectionPhase, MobileCore, MobileError, ServerProfile, identity::ValidatedProfile};

const DOCUMENT_BYTES: usize = 16 * 1024;
const MAX_MANAGED_PROFILES: usize = 16;
const RECOVERY_BUDGET: Duration = Duration::from_secs(120);
const STATUS_BUDGET: Duration = Duration::from_secs(5);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileOnionRolloverPhase {
    /// No locator change is pending.
    Current,
    /// A signed offer is staged and awaits its decision.
    Pending,
    /// The change is durable here. The old locator drains or the controller
    /// has not confirmed this device's commit yet.
    Committed,
    /// The pin could not be verified or a signed recovery is unfinished.
    RecoveryNeeded,
}

/// Local rollover state of one enrolled profile. It contains no locator.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileOnionRolloverStatus {
    pub phase: MobileOnionRolloverPhase,
    /// Last verified generation. Absent when the pin could not be verified.
    #[uniffi(default = None)]
    pub active_generation: Option<u64>,
    #[uniffi(default = None)]
    pub offer_expires_at_ms: Option<u64>,
    #[uniffi(default = false)]
    pub offer_expired: bool,
}

/// Scanned and required codes of one signed recovery history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileOnionRecoveryProgress {
    pub received: u32,
    pub total: u32,
}

/// Collects the QR codes of one signed recovery history in any order. The
/// result is untrusted input for `recover_onion_rollover`, nothing more.
#[derive(uniffi::Object)]
pub struct MobileOnionRecoveryScan(Mutex<RecoveryFrames>);

#[uniffi::export]
impl MobileOnionRecoveryScan {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(RecoveryFrames::default())))
    }

    /// Add one scanned text. Any other code is refused and changes nothing.
    pub fn add(&self, text: String) -> Result<MobileOnionRecoveryProgress, MobileError> {
        let progress = lock(&self.0)
            .add(&text)
            .map_err(|_| MobileError::InvalidProfile {
                detail: "This code does not belong to the scanned Onion recovery history.".into(),
            })?;
        Ok(MobileOnionRecoveryProgress {
            received: progress.received.into(),
            total: progress.total.into(),
        })
    }

    /// The complete history, or nothing while codes are missing. After an
    /// error the scan has to start again.
    pub fn bundle(&self) -> Result<Option<Vec<u8>>, MobileError> {
        lock(&self.0)
            .finish()
            .map_err(|_| MobileError::InvalidProfile {
                detail: "The scanned Onion recovery codes do not fit together.".into(),
            })
    }
}

/// Public details of a separate recovery service for review by a person.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileOnionRecoveryEndpoint {
    /// Identifies the exact reviewed document.
    pub endpoint_key: String,
    pub onion: String,
    pub node: String,
    pub fingerprint: String,
}

/// Why the durable pin is staged. `RolloverStatus` reports both alike.
#[derive(Clone, Copy)]
enum StagedPin {
    Offer { expires_at_ms: u64 },
    Recovering,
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
                state.phase = ConnectionPhase::Disconnected;
                state.detail = None;
                state.retryable_failure = false;
                state.next_retry_at_ms = None;
                self.shared.notify_link(&state);
            }
        }
        Ok(())
    }

    /// Read the retained pin of one mounted enrollment. This never dials,
    /// recovers or changes a route.
    pub async fn onion_rollover_status(
        &self,
        profile: ServerProfile,
        expected_role_key: String,
    ) -> Result<MobileOnionRolloverStatus, MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        let managed = self
            .shared
            .dialer
            .managed_for(&profile, &self.local)
            .filter(|managed| managed.role == expected_role_key)
            .ok_or_else(|| MobileError::Denied {
                detail: "Onion rollover status requires this profile's enrolled rollover role."
                    .into(),
            })?;
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| internal("Runtime stopped"))?;
        let work = runtime.spawn(async move {
            // A synchronization can hold the workflow for its whole dial budget.
            tokio::time::timeout(STATUS_BUDGET, managed.local_status())
                .await
                .unwrap_or_else(|_| Err(status_busy()))
        });
        tokio_util::task::AbortOnDropHandle::new(work)
            .await
            .map_err(|_| internal("Onion rollover status task stopped"))?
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

    /// Check a separately delivered recovery service document for review. No
    /// network is used and nothing is stored.
    pub fn review_onion_recovery_endpoint(
        &self,
        profile: ServerProfile,
        expected_role_key: String,
        document: String,
    ) -> Result<MobileOnionRecoveryEndpoint, MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        let managed = self.enrolled_for_recovery(&profile, &expected_role_key)?;
        let endpoint = recovery_endpoint(&managed, &document)?;
        let onion = endpoint.onion().ok_or_else(invalid_recovery_endpoint)?;
        Ok(MobileOnionRecoveryEndpoint {
            endpoint_key: blake3::hash(document.as_bytes()).to_hex().to_string(),
            onion: onion.to_string(),
            node: endpoint.node_id().to_string(),
            fingerprint: crate::qr::fingerprint(&hex::encode(endpoint.public_key()))?,
        })
    }

    /// Fetch this phone's signed history from its pinned recovery service,
    /// over Tor only. The untrusted result still has to pass
    /// `recover_onion_rollover`; no route, pin or checkpoint is changed here.
    pub async fn fetch_onion_recovery(
        &self,
        profile: ServerProfile,
        expected_role_key: String,
        endpoint_document: String,
    ) -> Result<Vec<u8>, MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        let managed = self.enrolled_for_recovery(&profile, &expected_role_key)?;
        let endpoint = recovery_endpoint(&managed, &endpoint_document)?;
        let dialer = self.shared.dialer.clone();
        let local = self.local.clone();
        let shared = self.shared.clone();
        let route_epoch = {
            let state = shared.state();
            if connection_active(state.phase, state.run.is_some()) {
                return Err(recovery_unreachable());
            }
            state.route_policy_epoch
        };
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| internal("Runtime stopped"))?;
        let work = runtime.spawn(async move {
            let deadline = Instant::now() + RECOVERY_BUDGET;
            let route =
                crate::android_vpn_jni::hub_route(&profile).map_err(|_| recovery_unreachable())?;
            let lifetime = route.lifetime;
            let cancellation = ConnectCancellation::new();
            let _retire = cancellation.clone().drop_guard();
            let fetch = async {
                let locator = endpoint.onion().ok_or(RolloverError::Scope)?;
                let isolation = MountedRollover::recovery_isolation(&endpoint)?;
                // While the VPN holds Tor only its own client may dial.
                let io = match route.client {
                    Some(client) => {
                        client
                            .dial_hub_isolated_before(
                                locator,
                                isolation,
                                ONION_BOOTSTRAP_TIMEOUT,
                                ONION_DIAL_TIMEOUT,
                                deadline,
                            )
                            .await
                    }
                    None => {
                        let client = dialer.tor_client().map_err(|_| {
                            ConnectFailure::new(
                                ConnectStage::TorBootstrap,
                                ConnectFailureKind::Unavailable,
                            )
                        })?;
                        client
                            .dial_isolated_retaining_client_before(
                                locator,
                                isolation,
                                ONION_BOOTSTRAP_TIMEOUT,
                                ONION_DIAL_TIMEOUT,
                                deadline,
                            )
                            .await
                    }
                }
                .map_err(ConnectFailure::from_onion)?;
                managed
                    .owner
                    .fetch_recovery_over(
                        io,
                        &local,
                        &endpoint,
                        ONION_HANDSHAKE_TIMEOUT,
                        deadline,
                        &cancellation,
                    )
                    .await
            };
            let result = tokio::select! {
                biased;
                () = lifetime.cancelled() => return Err(recovery_unreachable()),
                result = Box::pin(fetch) => result,
            };
            {
                let state = shared.state();
                if lifetime.is_cancelled()
                    || state.route_policy_epoch != route_epoch
                    || connection_active(state.phase, state.run.is_some())
                {
                    return Err(recovery_unreachable());
                }
            }
            result
                .and_then(|bundle| RecoveryBundle::to_json(bundle.transitions()))
                .map_err(recovery_fetch_failure)
        });
        tokio_util::task::AbortOnDropHandle::new(work)
            .await
            .map_err(|_| internal("Onion recovery task stopped"))?
    }
}

impl MobileCore {
    fn enrolled_for_recovery(
        &self,
        profile: &ValidatedProfile,
        expected_role_key: &str,
    ) -> Result<Arc<ProfileRollover>, MobileError> {
        self.shared
            .dialer
            .managed_for(profile, &self.local)
            .filter(|managed| managed.role == expected_role_key)
            .ok_or_else(|| MobileError::Denied {
                detail: "A recovery service requires this profile's enrolled rollover role.".into(),
            })
    }
}

fn recovery_endpoint(
    managed: &ProfileRollover,
    document: &str,
) -> Result<ConnectionProfile, MobileError> {
    let endpoint =
        ConnectionProfile::from_json(document).map_err(|_| invalid_recovery_endpoint())?;
    match managed.owner.check_recovery_endpoint(&endpoint) {
        Ok(()) => Ok(endpoint),
        Err(RolloverError::Scope) => Err(invalid_recovery_endpoint()),
        Err(RolloverError::Conflict) => Err(status_busy()),
        Err(_) => Err(recovery_failed()),
    }
}

/// A finished failed attempt keeps its run until the next connect or stop. It
/// no longer dials, and it is the usual state after a missed address change.
fn connection_active(phase: ConnectionPhase, has_run: bool) -> bool {
    has_run && phase != ConnectionPhase::Failed
}

fn invalid_recovery_endpoint() -> MobileError {
    MobileError::InvalidProfile {
        detail: "This is not a separate Onion recovery service with its own identity.".into(),
    }
}

fn recovery_unreachable() -> MobileError {
    MobileError::Transport {
        detail: "The Onion recovery service could not be reached.".into(),
    }
}

/// Fixed texts: neither the service nor its address appears in an error.
fn recovery_fetch_failure(error: RolloverError) -> MobileError {
    match error {
        RolloverError::Unsupported => MobileError::Session {
            detail: "The recovery service has no signed history for this phone.".into(),
        },
        RolloverError::Connect(_) => recovery_unreachable(),
        _ => MobileError::Connect {
            detail: "The recovery service returned no usable signed history for this phone.".into(),
        },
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

fn status_busy() -> MobileError {
    MobileError::Busy {
        detail: "The Onion rollover state is in use. Try again.".into(),
    }
}

fn local_rollover_status(
    status: &RolloverStatus,
    staged: Option<StagedPin>,
    now_ms: u64,
) -> MobileOnionRolloverStatus {
    let mut offer_expires_at_ms = None;
    let phase = match status.phase {
        RolloverPhase::Stable | RolloverPhase::Aborted => MobileOnionRolloverPhase::Current,
        RolloverPhase::Offered => MobileOnionRolloverPhase::Pending,
        RolloverPhase::Staged => match staged {
            Some(StagedPin::Offer { expires_at_ms }) => {
                offer_expires_at_ms = Some(expires_at_ms);
                MobileOnionRolloverPhase::Pending
            }
            Some(StagedPin::Recovering) | None => MobileOnionRolloverPhase::RecoveryNeeded,
        },
        // The journal keeps the last commit forever. Only a live drain window
        // or a missing confirmation still makes it worth reporting.
        RolloverPhase::Committed => {
            let settled = match status.drain_until_ms {
                Some(until) => now_ms >= until,
                None => status.commit_confirmed,
            };
            if settled {
                MobileOnionRolloverPhase::Current
            } else {
                MobileOnionRolloverPhase::Committed
            }
        }
    };
    MobileOnionRolloverStatus {
        phase,
        active_generation: Some(status.active_generation.get()),
        offer_expires_at_ms,
        offer_expired: offer_expires_at_ms.is_some_and(|expires| now_ms >= expires),
    }
}

fn unverified_rollover_status(active_generation: Option<u64>) -> MobileOnionRolloverStatus {
    MobileOnionRolloverStatus {
        phase: MobileOnionRolloverPhase::RecoveryNeeded,
        active_generation,
        offer_expires_at_ms: None,
        offer_expired: false,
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
    enrollment: RolloverEnrollment,
    /// Last staged pin read from the journal, bound to its exact checkpoint.
    staged: std::sync::Mutex<Option<(PinCheckpoint, StagedPin)>>,
}

impl ProfileRollover {
    /// A journal or workflow in use is reported as busy, never as a verdict.
    async fn local_status(&self) -> Result<MobileOnionRolloverStatus, MobileError> {
        let status = match self.owner.status().await {
            Ok(status) => status,
            Err(RolloverError::Conflict) => return Err(status_busy()),
            Err(_) => return Ok(unverified_rollover_status(None)),
        };
        let staged = if status.phase == RolloverPhase::Staged {
            match self.staged_pin() {
                Ok(staged) => Some(staged),
                Err(RolloverError::Conflict) => return Err(status_busy()),
                Err(_) => {
                    return Ok(unverified_rollover_status(Some(
                        status.active_generation.get(),
                    )));
                }
            }
        } else {
            None
        };
        Ok(local_rollover_status(&status, staged, now_ms()))
    }

    /// The checkpoint commits to the exact offer or recovery plan, so one read
    /// per staged pin suffices. The managed carrier retires its connections
    /// when it finds the journal locked, so avoid every further read.
    fn staged_pin(&self) -> Result<StagedPin, RolloverError> {
        let retained = self
            .checkpoints
            .current(&self.checkpoints.scope)?
            .ok_or(RolloverError::Checkpoint)?;
        let cached = *lock(&self.staged);
        if let Some((checkpoint, staged)) = cached
            && checkpoint == retained
        {
            return Ok(staged);
        }
        let snapshot =
            RoutePinStore::open(&self.journal, self.enrollment.clone(), retained)?.current()?;
        if snapshot.checkpoint() != retained {
            return Err(RolloverError::Conflict);
        }
        let staged = if snapshot.is_recovering() {
            StagedPin::Recovering
        } else {
            let pending = snapshot.pending().ok_or(RolloverError::Conflict)?;
            StagedPin::Offer {
                expires_at_ms: pending.offer.expires_at_ms,
            }
        };
        *lock(&self.staged) = Some((retained, staged));
        Ok(staged)
    }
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
            reviewed.enrollment.clone(),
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
        .map_err(|error| match error {
            // Another holder of an existing journal says nothing about its pin.
            RolloverError::Conflict if !provision => status_busy(),
            _ => mount_failed(),
        })?;
        mounted.insert(
            reviewed.review.profile_key,
            Arc::new(ProfileRollover {
                role: reviewed.review.role_key,
                journal: journal.to_path_buf(),
                checkpoints: checkpoint,
                carrier,
                owner: Arc::new(owner),
                enrollment: reviewed.enrollment,
                staged: std::sync::Mutex::new(None),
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

    #[test]
    fn scanned_recovery_codes_are_collected_in_any_order() -> Result<(), Box<dyn std::error::Error>>
    {
        let bundle: Vec<u8> = (0_u8..=250).cycle().take(1_200).collect();
        let frames = harw_protocol::onion_rollover::recovery_frames(&bundle)?;
        let scan = MobileOnionRecoveryScan::new();
        assert_eq!(scan.bundle()?, None);
        for (received, frame) in (1..).zip(frames.iter().rev()) {
            assert_eq!(scan.bundle()?, None);
            assert!(matches!(
                scan.add("HARW:OTHER".into()),
                Err(MobileError::InvalidProfile { .. })
            ));
            for _ in 0..2 {
                assert_eq!(
                    scan.add(frame.clone())?,
                    MobileOnionRecoveryProgress { received, total: 3 }
                );
            }
        }
        assert_eq!(scan.bundle()?, Some(bundle));
        Ok(())
    }

    #[test]
    fn a_failed_attempt_does_not_block_the_recovery_fetch() {
        assert!(!connection_active(ConnectionPhase::Failed, true));
        for phase in [
            ConnectionPhase::Connecting,
            ConnectionPhase::Connected,
            ConnectionPhase::Reconnecting,
        ] {
            assert!(connection_active(phase, true));
        }
        for phase in [ConnectionPhase::Disconnected, ConnectionPhase::Failed] {
            assert!(!connection_active(phase, false));
        }
    }

    #[test]
    fn a_missing_history_is_told_apart_from_an_unreachable_service() {
        assert!(matches!(
            recovery_fetch_failure(RolloverError::Unsupported),
            MobileError::Session { .. }
        ));
        assert!(matches!(
            recovery_fetch_failure(route_retired().into()),
            MobileError::Transport { .. }
        ));
        for error in [
            RolloverError::Scope,
            RolloverError::Probe,
            RolloverError::Capacity,
        ] {
            assert!(matches!(
                recovery_fetch_failure(error),
                MobileError::Connect { .. }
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

    #[test]
    fn local_status_separates_pending_offers_recovery_and_settled_commits()
    -> Result<(), Box<dyn std::error::Error>> {
        let generation = LocatorGeneration::new(4)?;
        let report = |phase, commit_confirmed, drain_until_ms| RolloverStatus {
            phase,
            active_generation: generation,
            reserved_high_water: generation,
            progress: None,
            commit_confirmed,
            drain_until_ms,
        };
        let expected = |phase| MobileOnionRolloverStatus {
            phase,
            active_generation: Some(4),
            offer_expires_at_ms: None,
            offer_expired: false,
        };
        for (status, phase) in [
            (
                report(RolloverPhase::Stable, false, None),
                MobileOnionRolloverPhase::Current,
            ),
            (
                report(RolloverPhase::Aborted, false, None),
                MobileOnionRolloverPhase::Current,
            ),
            (
                report(RolloverPhase::Offered, false, None),
                MobileOnionRolloverPhase::Pending,
            ),
            (
                report(RolloverPhase::Staged, false, None),
                MobileOnionRolloverPhase::RecoveryNeeded,
            ),
            (
                report(RolloverPhase::Committed, false, None),
                MobileOnionRolloverPhase::Committed,
            ),
            (
                report(RolloverPhase::Committed, true, None),
                MobileOnionRolloverPhase::Current,
            ),
            (
                report(RolloverPhase::Committed, true, Some(101)),
                MobileOnionRolloverPhase::Committed,
            ),
            (
                report(RolloverPhase::Committed, false, Some(100)),
                MobileOnionRolloverPhase::Current,
            ),
        ] {
            assert_eq!(local_rollover_status(&status, None, 100), expected(phase));
        }
        let staged = report(RolloverPhase::Staged, false, None);
        assert_eq!(
            local_rollover_status(&staged, Some(StagedPin::Recovering), 100),
            expected(MobileOnionRolloverPhase::RecoveryNeeded)
        );
        let offer = Some(StagedPin::Offer { expires_at_ms: 100 });
        for (now, expired) in [(99, false), (100, true), (101, true)] {
            assert_eq!(
                local_rollover_status(&staged, offer, now),
                MobileOnionRolloverStatus {
                    offer_expires_at_ms: Some(100),
                    offer_expired: expired,
                    ..expected(MobileOnionRolloverPhase::Pending)
                }
            );
        }
        Ok(())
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
        let status = |role_key: &str| {
            runtime
                .block_on(phone.onion_rollover_status(profile.profile.clone(), role_key.to_owned()))
        };
        assert!(matches!(
            status(&found.role_key),
            Err(MobileError::Denied { .. })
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
        let current = MobileOnionRolloverStatus {
            phase: MobileOnionRolloverPhase::Current,
            active_generation: Some(1),
            offer_expires_at_ms: None,
            offer_expired: false,
        };
        assert_eq!(status(&found.role_key)?, current);
        assert!(matches!(
            status("wrong role"),
            Err(MobileError::Denied { .. })
        ));
        let (_, helper) = restore_identity(&[14; 32], "recovery fixture".into())?;
        let service = |node: &LocalNode, onion: &str| {
            serde_json::json!({
                "version": 1, "label": "recovery", "onion": onion,
                "server_node_id": node.node_id().as_str(),
                "server_public_key_hex": hex::encode(&node.identity.public_key),
            })
        };
        let separate = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
        let check = |role_key: &str, value: &serde_json::Value| {
            phone.review_onion_recovery_endpoint(
                profile.profile.clone(),
                role_key.to_owned(),
                value.to_string(),
            )
        };
        let valid = service(&helper, separate);
        let endpoint = check(&found.role_key, &valid)?;
        assert_eq!(endpoint.onion, separate);
        assert_eq!(endpoint.node, helper.node_id().to_string());
        assert!(matches!(
            check("wrong role", &valid),
            Err(MobileError::Denied { .. })
        ));
        let mut direct = valid.clone();
        direct["endpoint"] = "192.0.2.2:443".into();
        for refused in [
            direct,
            service(&server, separate),
            service(&client, separate),
            service(&helper, genesis),
            serde_json::Value::Null,
        ] {
            assert!(matches!(
                check(&found.role_key, &refused),
                Err(MobileError::InvalidProfile { .. })
            ));
        }
        assert_eq!(floor.current(found.role_key.clone())?, retained);
        // A journal in use is unknown. It is not a failed verification.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(journal.join("writer.lock"))?;
        held.lock()?;
        assert!(matches!(
            status(&found.role_key),
            Err(MobileError::Busy { .. })
        ));
        drop(held);
        assert_eq!(status(&found.role_key)?, current);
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
        assert_eq!(status(&found.role_key)?, unverified_rollover_status(None));
        *lock(&floor.0) = retained.clone();
        assert_eq!(status(&found.role_key)?, current);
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
