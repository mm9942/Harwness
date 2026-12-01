use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::LocalNode;
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ClientChannel};
use harw_protocol::onion_rollover::{RolloverPlane, RouteScope};
use harw_session_remote::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage,
    ConnectionProfile, OnionConnectBudgets, PlatformOnionNetwork, PlatformRolloverCarrier,
    RemoteConnection,
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MountedRollover, PinCheckpoint,
        PinMount, RolloverEnrollment, RolloverError,
    },
};
use serde::Deserialize;
use tokio::time::Instant;

use super::{Dialer, ONION_BOOTSTRAP_TIMEOUT, ONION_DIAL_TIMEOUT, ONION_HANDSHAKE_TIMEOUT, lock};
use crate::{MobileCore, MobileError, ServerProfile, identity::ValidatedProfile};

const DOCUMENT_BYTES: usize = 16 * 1024;
const MAX_MANAGED_PROFILES: usize = 16;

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
    scope: RouteScope,
    authority_public_key_hex: String,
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
    let enrollment = RolloverEnrollment::from_trusted_profile(
        scope.clone(),
        &pinned,
        &local.identity,
        authority,
        LocatorGeneration::FIRST,
    )
    .map_err(|_| invalid_role())?;

    let profile_key = profile_key(profile, local).ok_or_else(invalid_role)?;
    let mut role = blake3::Hasher::new_derive_key("harw/mobile/onion-rollover-role/v1");
    role.update(profile_key.as_bytes());
    role.update(&scope.commitment().map_err(|_| invalid_role())?);
    role.update(authority_fingerprint.as_bytes());
    let review = MobileOnionRolloverReview {
        profile_key,
        role_key: role.finalize().to_hex().to_string(),
        service: scope.service,
        deployment: scope.deployment,
        tenant: scope.tenant,
        node: scope.node,
        recipient: scope.recipient_node,
        genesis_locator: public.genesis_locator,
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
        let mut mounted = lock(&self.inner.managed);
        if let Some(previous) = mounted.get(&reviewed.review.profile_key) {
            return (previous.role == reviewed.review.role_key)
                .then_some(false)
                .ok_or_else(invalid_role);
        }
        if mounted.len() >= MAX_MANAGED_PROFILES {
            return Err(MobileError::Busy {
                detail: "Too many active Onion rollover profiles".into(),
            });
        }
        let checkpoint = Arc::new(Checkpoints {
            scope: reviewed.enrollment.scope().clone(),
            role_key: reviewed.review.role_key.clone(),
            owner: checkpoint,
        });
        let (carrier, owner) = PlatformRolloverCarrier::mount(
            journal,
            reviewed.enrollment,
            checkpoint,
            if provision {
                PinMount::ProvisionIfAbsent
            } else {
                PinMount::ReconcileExisting
            },
            local,
            Arc::new(profile.verifier.clone()),
            self.inner.channels.clone(),
            OnionConnectBudgets {
                bootstrap: ONION_BOOTSTRAP_TIMEOUT,
                dial: ONION_DIAL_TIMEOUT,
                node_handshake: ONION_HANDSHAKE_TIMEOUT,
            },
        )
        .map_err(|_| MobileError::Connect {
            detail: "Cannot verify the persisted Onion rollover role and device checkpoint".into(),
        })?;
        mounted.insert(
            reviewed.review.profile_key,
            Arc::new(ProfileRollover {
                role: reviewed.review.role_key,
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
    ) -> Result<(), ConnectFailure> {
        let mut epoch = lock(&self.inner.network);
        let route = self.optional_onion_route(anchor, &mut epoch)?;
        let network = match route.protected {
            Some(client) => PlatformOnionNetwork::Protected(client),
            None => PlatformOnionNetwork::Physical(
                self.tor_client().map_err(|_| super::onion_unavailable())?,
            ),
        };
        managed
            .carrier
            .bind(
                self.inner.channels.network_generation(),
                network,
                route.lifetime,
            )
            .map_err(rollover_failure)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn acquire_managed(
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
        self.bind_managed(anchor, managed)?;
        let deadline = Instant::now() + budget;
        let operation = async {
            managed.owner.synchronize(cancellation).await?;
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
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(super::route_retired()),
            () = tokio::time::sleep_until(deadline) => Err(ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Timeout)),
            result = operation => result.map_err(rollover_failure),
        }
    }
}

fn rollover_failure(error: RolloverError) -> ConnectFailure {
    match error {
        RolloverError::Connect(error) => error,
        RolloverError::Stale | RolloverError::Conflict => super::route_retired(),
        RolloverError::Scope | RolloverError::Signature => {
            ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::PinMismatch)
        }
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
    fn public_review_is_bound_to_the_actual_profile_and_enrolled_device()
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
        Ok(())
    }
}
