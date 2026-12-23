//! Operator-provisioned observer authority for the managed Owner publication.

use std::{
    future::Future,
    io::Read as _,
    os::unix::fs::MetadataExt as _,
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_cloud_gateway::owner_process_proof::hub_observer::LocalHubSuccessorPolicy;
use harw_node_listener::{HubSuccessorProofHandler, HubSuccessorPublication};
use harw_node_transport::{
    NodeBody, NodeIdentity, empty_body, node_key_fingerprint, owner_process_channel_binding_of,
};
use harw_onion::OnionLocator;
use harw_protocol::{
    PortError,
    onion_rollover::{
        Digest, ML_DSA_87_SIGNATURE_BYTES, digest,
        hub_observer::{HubObserverCheckpoint, HubObserverScope},
    },
};
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::Deserialize;

use super::{ConfiguredOwnerProof, ProofGate, pin_read, unavailable};
use crate::onion_rollover::PrivateDirectory;

mod genesis_status;
mod managed_status;
pub(super) use genesis_status::{confirm_genesis_snapshot, read_genesis_snapshot};
pub(super) use managed_status::{confirm_managed_snapshot, read_managed_snapshot};

const ENROLLMENT_FILE: &str = "owner-placement-observer.toml";
const CHECKPOINT_FILE: &str = "owner-placement-observer-checkpoint.json";
const GENESIS_PROOF_FILE: &str = "owner-placement-observer-genesis.json";
const ENROLLMENT_LIMIT: u64 = 16 * 1024;
const CHECKPOINT_LIMIT: u64 = 24 * 1024;
const OBSERVER_KEY_BYTES: usize = 2592;
const PROOF_WINDOW: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentFile {
    scope: HubObserverScope,
    observer_authority_public_key_hex: String,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct SignedCheckpoint {
    checkpoint: HubObserverCheckpoint,
    signature: Vec<u8>,
}

pub(super) struct ObserverPins<'a> {
    pub(super) owner: &'a NodeIdentity,
    pub(super) process_key: &'a [u8],
    pub(super) hub: &'a ProofGate,
    pub(super) hub_onion: Option<&'a str>,
    pub(super) client_authority: Option<Digest>,
}

pub(super) struct ConfiguredObserver {
    directory: PrivateDirectory,
    enrollment_digest: Digest,
    managed_enrollment: ArtifactVersion,
    scope: HubObserverScope,
    authority: ParsedPublicKey,
    raw_authority: Vec<u8>,
    client_authority: Digest,
    withdrawn: AtomicBool,
}

impl ConfiguredObserver {
    pub(super) fn open(path: &Path, pins: ObserverPins<'_>) -> Result<Option<Self>, PortError> {
        let directory = PrivateDirectory::open(path).map_err(|_| unavailable())?;
        let Some((bytes, version)) =
            read_private_version(&directory, ENROLLMENT_FILE, ENROLLMENT_LIMIT)?
        else {
            return Ok(None);
        };
        let enrollment: EnrollmentFile =
            toml::from_str(std::str::from_utf8(&bytes).map_err(|_| unavailable())?)
                .map_err(|_| unavailable())?;
        let scope = enrollment.scope;
        scope.commitment().map_err(|_| unavailable())?;
        let client_authority = pins.client_authority.ok_or_else(unavailable)?;
        let hub = pins
            .hub_onion
            .ok_or_else(unavailable)?
            .parse::<OnionLocator>()
            .map_err(|_| unavailable())?;
        if scope.client_authority_key != client_authority
            || scope.hub_node != pins.hub.hub.as_str()
            || scope.hub_transport_key != pins.hub.hub_key
            || scope.hub_onion != hub.to_string()
            || scope.owner_node != pins.owner.node_id.as_str()
            || Some(scope.owner_transport_key) != node_key_fingerprint(&pins.owner.public_key)
            || Some(scope.owner_process_key) != node_key_fingerprint(pins.process_key)
            || enrollment.observer_authority_public_key_hex.len() != OBSERVER_KEY_BYTES * 2
        {
            return Err(unavailable());
        }
        let key = data_encoding::HEXLOWER
            .decode(enrollment.observer_authority_public_key_hex.as_bytes())
            .map_err(|_| unavailable())?;
        if digest(&key) != scope.observer_authority_key {
            return Err(unavailable());
        }
        let authority = ParsedPublicKey::new(&ML_DSA_87, &key).map_err(|_| unavailable())?;
        Ok(Some(Self {
            directory,
            enrollment_digest: version.digest,
            managed_enrollment: version,
            scope,
            authority,
            raw_authority: key,
            client_authority,
            withdrawn: AtomicBool::new(false),
        }))
    }

    fn enrollment_current(&self) -> Result<(), PortError> {
        if self.withdrawn.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let same = read_private(&self.directory, ENROLLMENT_FILE, ENROLLMENT_LIMIT)
            .is_ok_and(|bytes| bytes.is_some_and(|bytes| digest(&bytes) == self.enrollment_digest));
        if !same {
            self.withdrawn.store(true, Ordering::Release);
        }
        if self.withdrawn.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        Ok(())
    }

    fn candidate(&self) -> Result<(HubObserverCheckpoint, Digest), PortError> {
        self.enrollment_current()?;
        let bytes = read_private(&self.directory, CHECKPOINT_FILE, CHECKPOINT_LIMIT)?
            .ok_or_else(unavailable)?;
        let signed: SignedCheckpoint = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        verify_candidate(&self.scope, &self.authority, &signed)?;
        Ok((signed.checkpoint, digest(&bytes)))
    }

    fn candidate_current(&self, expected: Digest) -> Result<(), PortError> {
        self.enrollment_current()?;
        let bytes = read_private(&self.directory, CHECKPOINT_FILE, CHECKPOINT_LIMIT)?
            .ok_or_else(unavailable)?;
        if digest(&bytes) != expected {
            return Err(unavailable());
        }
        Ok(())
    }
}

fn verify_candidate(
    scope: &HubObserverScope,
    authority: &ParsedPublicKey,
    signed: &SignedCheckpoint,
) -> Result<(), PortError> {
    let candidate = &signed.checkpoint;
    let locator = candidate
        .owner_route
        .locator
        .parse::<OnionLocator>()
        .map_err(|_| unavailable())?;
    if signed.signature.len() != ML_DSA_87_SIGNATURE_BYTES
        || locator.to_string() != candidate.owner_route.locator
    {
        return Err(unavailable());
    }
    let transcript = candidate.transcript(scope).map_err(|_| unavailable())?;
    authority
        .verify_sig(&transcript, &signed.signature)
        .map_err(|_| unavailable())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ArtifactVersion {
    metadata: ArtifactMetadata,
    digest: Digest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ArtifactMetadata {
    device: u64,
    inode: u64,
    length: u64,
    ctime: i64,
    ctime_ns: i64,
}

impl From<std::fs::Metadata> for ArtifactMetadata {
    fn from(metadata: std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            ctime: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
        }
    }
}

fn read_private(
    directory: &PrivateDirectory,
    name: &str,
    limit: u64,
) -> Result<Option<Vec<u8>>, PortError> {
    read_private_version(directory, name, limit).map(|artifact| artifact.map(|(bytes, _)| bytes))
}

fn read_private_version(
    directory: &PrivateDirectory,
    name: &str,
    limit: u64,
) -> Result<Option<(Vec<u8>, ArtifactVersion)>, PortError> {
    directory.still_owned().map_err(|_| unavailable())?;
    let Some(file) = directory.file(name).map_err(|_| unavailable())? else {
        return Ok(None);
    };
    let before = ArtifactMetadata::from(file.metadata().map_err(|_| unavailable())?);
    if before.length == 0 || before.length > limit {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable())?;
    let after = ArtifactMetadata::from(file.metadata().map_err(|_| unavailable())?);
    directory.require_file(&file).map_err(|_| unavailable())?;
    if bytes.len() as u64 != before.length
        || before != after
        || !directory
            .same_file(name, &file)
            .map_err(|_| unavailable())?
    {
        return Err(unavailable());
    }
    directory.still_owned().map_err(|_| unavailable())?;
    let version = ArtifactVersion {
        metadata: after,
        digest: digest(&bytes),
    };
    Ok(Some((bytes, version)))
}

impl HubSuccessorProofHandler for ConfiguredOwnerProof {
    fn handle<'a>(
        &'a self,
        request: Request<Incoming>,
        publication: &'a HubSuccessorPublication,
    ) -> Pin<Box<dyn Future<Output = Response<NodeBody>> + Send + 'a>> {
        Box::pin(async move {
            let Some(observer) = &self.observer else {
                return refusal();
            };
            // Do not open the local checkpoint or use a signing slot for other
            // authenticated nodes, including enrolled Client devices.
            let expected_hub = |request: &Request<Incoming>| {
                owner_process_channel_binding_of(request).is_some_and(|channel| {
                    !channel.is_dialer()
                        && channel.peer().node_id == self.gate.hub
                        && channel.verified_peer_key_fingerprint() == Some(self.gate.hub_key)
                })
            };
            if !expected_hub(&request) || !publication.is_current() {
                return refusal();
            }
            let expires_at = Instant::now() + PROOF_WINDOW;
            let work = async {
                let gate = Arc::clone(&self.gate);
                let read = Arc::clone(observer);
                let (candidate, version) = pin_read(move || {
                    gate.current()?;
                    read.candidate()
                })
                .await?;
                if !publication.is_current() {
                    return Err(unavailable());
                }
                let publication_current = || publication.is_current();
                let result = self
                    .signer
                    .handle_hub_successor(
                        request,
                        LocalHubSuccessorPolicy {
                            scope: &observer.scope,
                            candidate: &candidate,
                            active_client_scope: publication.client_scope(),
                            active_client_authority: observer.client_authority,
                            active_route: publication.active_route(),
                            active_client_record: publication.active_client_record(),
                            expires_at,
                            publication_current: &publication_current,
                        },
                    )
                    .await;
                if result.status() == StatusCode::OK {
                    let gate = Arc::clone(&self.gate);
                    let read = Arc::clone(observer);
                    pin_read(move || {
                        gate.current()?;
                        read.candidate_current(version)
                    })
                    .await?;
                    if !publication.is_current() {
                        return Err(unavailable());
                    }
                }
                Ok(result)
            };
            match tokio::time::timeout_at(expires_at.into(), work).await {
                Ok(Ok(response)) => response,
                _ => refusal(),
            }
        })
    }
}

fn refusal() -> Response<NodeBody> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_protocol::onion_rollover::{RouteVersion, hub_observer::HUB_OBSERVER_VERSION};

    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn owner_accepts_exact_signed_checkpoint_and_refuses_changed_trust() -> TestResult {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[7; 32])
            .map_err(ctx("observer authority"))?;
        let public = key.public_key().as_ref();
        let authority =
            ParsedPublicKey::new(&ML_DSA_87, public).map_err(ctx("parse observer public key"))?;
        let scope = HubObserverScope {
            deployment: "test".into(),
            client_scope: [1; 32],
            client_authority_key: [2; 32],
            owner_node: "owner".into(),
            owner_transport_key: [3; 32],
            owner_process_key: [4; 32],
            hub_node: "hub".into(),
            hub_transport_key: [5; 32],
            hub_onion: "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:65535"
                .into(),
            observer_authority_id: "observer".into(),
            observer_authority_version: 1,
            observer_authority_key: digest(public),
        };
        let checkpoint = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: scope.commitment().map_err(ctx("scope commitment"))?,
            prior: Some([6; 32]),
            owner_route: RouteVersion {
                generation: 2,
                locator: "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443"
                    .into(),
            },
            client_record: [9; 32],
        };
        let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
        let transcript = checkpoint
            .transcript(&scope)
            .map_err(ctx("checkpoint transcript"))?;
        assert_eq!(
            key.sign(&transcript, &mut signature)
                .map_err(ctx("sign observer checkpoint"))?,
            ML_DSA_87_SIGNATURE_BYTES,
        );
        let mut record = SignedCheckpoint {
            checkpoint,
            signature,
        };
        verify_candidate(&scope, &authority, &record).map_err(ctx("exact candidate"))?;
        record.checkpoint.client_record = [10; 32];
        assert!(verify_candidate(&scope, &authority, &record).is_err());
        Ok(())
    }

    #[test]
    fn maximum_raw_signature_array_fits_the_bounded_checkpoint_file() -> TestResult {
        let signature = vec![255_u8; ML_DSA_87_SIGNATURE_BYTES];
        let encoded = serde_json::to_vec(&signature).map_err(ctx("JSON array encoding"))?;
        assert!(encoded.len() + 1024 < CHECKPOINT_LIMIT as usize);
        Ok(())
    }
}
