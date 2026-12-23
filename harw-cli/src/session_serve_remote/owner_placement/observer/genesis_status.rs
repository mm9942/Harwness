//! Policy for the separately enabled Owner Status lane before the first
//! signed Client Commit. The listener witness decides whether that Commit
//! exists. Nothing here keeps state that could reopen a closed lane.

use std::sync::atomic::AtomicBool;
use std::{future::Future, pin::Pin, sync::Arc, time::Instant};

use aws_lc_rs::signature::ParsedPublicKey;
use harw_cloud_gateway::{
    owner_process_proof::genesis_status::CurrentGenesisStatus,
    owner_proof_exchange::{LocalGenesisOwnerStatusPolicy, ManagedOwnerProofFreshness},
};
use harw_node_listener::{
    ListenerError,
    rollover::{GenesisOwnerStatusHandler, GenesisStatusPublication},
};
use harw_node_transport::{NodeBody, owner_process_channel_binding_of};
use harw_onion::OnionLocator;
use harw_protocol::{
    PortError,
    onion_rollover::{
        Digest, ML_DSA_87_SIGNATURE_BYTES, RouteScope, RouteVersion,
        hub_observer::{HubGenesisProof, HubObserverScope, genesis_status::GenesisStatusStamp},
    },
};
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::Deserialize;

use super::super::{ConfiguredOwnerProof, ProofGate, pin_read, unavailable};
use super::managed_status::{ObserverFreshness, refresh_snapshot};
use super::{
    ArtifactVersion, CHECKPOINT_LIMIT, ConfiguredObserver, GENESIS_PROOF_FILE, PROOF_WINDOW,
    read_private_version, refusal,
};

/// The same signed content as the Hub's `genesis_proof_file`. A managed
/// checkpoint never parses as this record.
#[derive(Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct SignedGenesisProof {
    proof: HubGenesisProof,
    signature: Vec<u8>,
}

fn verify_genesis(
    scope: &HubObserverScope,
    authority: &ParsedPublicKey,
    signed: &SignedGenesisProof,
) -> Result<(), PortError> {
    let route = &signed.proof.genesis_route;
    let locator = route
        .locator
        .parse::<OnionLocator>()
        .map_err(|_| unavailable())?;
    if signed.signature.len() != ML_DSA_87_SIGNATURE_BYTES || locator.to_string() != route.locator {
        return Err(unavailable());
    }
    let transcript = signed.proof.transcript(scope).map_err(|_| unavailable())?;
    authority
        .verify_sig(&transcript, &signed.signature)
        .map_err(|_| unavailable())?;
    // This also refuses the Hub host as the Owner address.
    GenesisStatusStamp::from_proof(scope, &signed.proof)
        .map(|_| ())
        .map_err(|_| unavailable())
}

pub(in super::super) struct GenesisSnapshot {
    signed: SignedGenesisProof,
    version: ArtifactVersion,
}

impl GenesisSnapshot {
    pub(in super::super) fn genesis_stamp(
        &self,
        observer: &ConfiguredObserver,
    ) -> Result<GenesisStatusStamp, PortError> {
        GenesisStatusStamp::from_proof(&observer.scope, &self.signed.proof)
            .map_err(|_| unavailable())
    }

    fn matches_publication(
        &self,
        observer: &ConfiguredObserver,
        scope: &RouteScope,
        route: &RouteVersion,
        record: Digest,
    ) -> Result<GenesisStatusStamp, PortError> {
        observer
            .scope
            .matches_client(scope, observer.client_authority)
            .map_err(|_| unavailable())?;
        let proof = &self.signed.proof;
        if proof.genesis_route != *route || proof.genesis_record != record {
            return Err(unavailable());
        }
        self.genesis_stamp(observer)
    }
}

impl ConfiguredObserver {
    fn genesis_snapshot(&self) -> Result<GenesisSnapshot, PortError> {
        self.current_managed_enrollment()?;
        let (bytes, version) =
            read_private_version(&self.directory, GENESIS_PROOF_FILE, CHECKPOINT_LIMIT)?
                .ok_or_else(unavailable)?;
        let signed: SignedGenesisProof = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        verify_genesis(&self.scope, &self.authority, &signed)?;
        self.current_managed_enrollment()?;
        Ok(GenesisSnapshot { signed, version })
    }
}

pub(in super::super) async fn read_genesis_snapshot(
    gate: &Arc<ProofGate>,
    observer: &Arc<ConfiguredObserver>,
) -> Result<GenesisSnapshot, PortError> {
    let gate = Arc::clone(gate);
    let observer = Arc::clone(observer);
    pin_read(move || {
        gate.current()?;
        let snapshot = observer.genesis_snapshot()?;
        gate.current()?;
        Ok(snapshot)
    })
    .await
}

pub(in super::super) async fn confirm_genesis_snapshot(
    gate: &Arc<ProofGate>,
    observer: &Arc<ConfiguredObserver>,
    selected: &GenesisSnapshot,
) -> Result<(), PortError> {
    refresh_snapshot(gate, observer, GENESIS_PROOF_FILE, selected.version).await
}

fn listener_unavailable() -> ListenerError {
    ListenerError::Host("genesis owner status unavailable".into())
}

impl GenesisOwnerStatusHandler for ConfiguredOwnerProof {
    fn select_stamp<'a>(
        &'a self,
        publication: &'a GenesisStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Result<GenesisStatusStamp, ListenerError>> + Send + 'a>> {
        Box::pin(async move {
            let observer = self.observer.as_ref().ok_or_else(listener_unavailable)?;
            if !publication.is_current() {
                return Err(listener_unavailable());
            }
            let selected = read_genesis_snapshot(&self.gate, observer)
                .await
                .map_err(|_| listener_unavailable())?;
            let stamp = selected
                .matches_publication(
                    observer,
                    publication.client_scope(),
                    publication.genesis_route(),
                    publication.genesis_record(),
                )
                .map_err(|_| listener_unavailable())?;
            if !publication.is_current() {
                return Err(listener_unavailable());
            }
            Ok(stamp)
        })
    }

    fn handle_proof<'a>(
        &'a self,
        request: Request<Incoming>,
        publication: &'a GenesisStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Response<NodeBody>> + Send + 'a>> {
        Box::pin(async move {
            let Some(observer) = &self.observer else {
                return refusal();
            };
            let Some(channel) = owner_process_channel_binding_of(&request).filter(|channel| {
                !channel.is_dialer()
                    && channel.peer().node_id == self.gate.hub
                    && channel.verified_peer_key_fingerprint() == Some(self.gate.hub_key)
            }) else {
                return refusal();
            };
            if !publication.is_current() {
                return refusal();
            }
            let deadline = Instant::now() + PROOF_WINDOW;
            let work = async {
                let selected = read_genesis_snapshot(&self.gate, observer).await?;
                let stamp = selected.matches_publication(
                    observer,
                    publication.client_scope(),
                    publication.genesis_route(),
                    publication.genesis_record(),
                )?;
                if !publication.is_current() {
                    return Err(unavailable());
                }
                let freshness = ObserverFreshness {
                    gate: Arc::clone(&self.gate),
                    observer: Arc::clone(observer),
                    file: GENESIS_PROOF_FILE,
                    version: selected.version,
                    retired: AtomicBool::new(false),
                };
                let result = self
                    .signer
                    .handle_genesis_observe(
                        request,
                        LocalGenesisOwnerStatusPolicy {
                            scope: &observer.scope,
                            proof: &selected.signed.proof,
                            observer_key: &observer.raw_authority,
                            observer_signature: &selected.signed.signature,
                            current: CurrentGenesisStatus {
                                client_scope: publication.client_scope(),
                                client_authority: observer.client_authority,
                                genesis_route: publication.genesis_route(),
                                genesis_record: publication.genesis_record(),
                                expected_observer_proof: stamp.observer_proof(),
                            },
                            publication: publication.launch(),
                            freshness: &freshness,
                        },
                    )
                    .await;
                if result.status() == StatusCode::OK {
                    freshness.refresh().await?;
                    if !publication.is_current()
                        || channel.verified_peer_key_fingerprint() != Some(self.gate.hub_key)
                    {
                        return Err(unavailable());
                    }
                }
                Ok(result)
            };
            match tokio::time::timeout_at(deadline.into(), work).await {
                Ok(Ok(response)) => response,
                _ => refusal(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::atomic::Ordering};

    use aws_lc_rs::signature::{KeyPair, ML_DSA_87, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_protocol::{
        channel::CLIENT_ONION_SERVICE,
        onion_rollover::{
            RolloverPlane, digest,
            hub_observer::{
                HUB_GENESIS_PROOF_VERSION, HUB_OBSERVER_VERSION, HubObserverCheckpoint,
            },
        },
    };

    use super::super::{CHECKPOINT_FILE, ENROLLMENT_FILE, ENROLLMENT_LIMIT, SignedCheckpoint};
    use super::*;
    use crate::{
        onion_rollover::PrivateDirectory,
        test_support::{TestResult, ctx, some_or},
    };

    const HUB: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";
    const GENESIS: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const RECORD: Digest = [9; 32];

    struct Fixture {
        temp: tempfile::TempDir,
        key: PqdsaKeyPair,
        client_scope: RouteScope,
        observer: ConfiguredObserver,
    }

    fn write_private(path: &Path, bytes: &[u8]) -> TestResult {
        fs::write(path, bytes).map_err(ctx("write protected observer fixture"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("fixture file mode"))
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir().map_err(ctx("private observer fixture directory"))?;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))
                .map_err(ctx("fixture directory mode"))?;
            let key = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[7; 32])
                .map_err(ctx("observer authority"))?;
            let raw_authority = key.public_key().as_ref().to_vec();
            let authority =
                ParsedPublicKey::new(&ML_DSA_87, &raw_authority).map_err(ctx("observer pin"))?;
            let client_scope = RouteScope {
                deployment: "deployment".into(),
                service: CLIENT_ONION_SERVICE.into(),
                plane: RolloverPlane::Client,
                node: "owner".into(),
                transport_fingerprint: [3; 32],
                tenant: "tenant".into(),
                recipient_node: "tablet".into(),
                recipient_fingerprint: [6; 32],
                enrollment_revision: 1,
                policy_revision: 1,
                authority_id: "rotation-controller".into(),
                authority_version: 1,
            };
            let scope = HubObserverScope {
                deployment: client_scope.deployment.clone(),
                client_scope: client_scope.commitment().map_err(ctx("Client scope"))?,
                client_authority_key: [2; 32],
                owner_node: client_scope.node.clone(),
                owner_transport_key: [3; 32],
                owner_process_key: [4; 32],
                hub_node: "hub".into(),
                hub_transport_key: [5; 32],
                hub_onion: HUB.into(),
                observer_authority_id: "observer".into(),
                observer_authority_version: 1,
                observer_authority_key: digest(&raw_authority),
            };
            write_private(
                &temp.path().join(ENROLLMENT_FILE),
                b"protected enrollment fixture",
            )?;
            let directory =
                PrivateDirectory::open(temp.path()).map_err(ctx("open observer directory"))?;
            let (_, enrollment) = some_or(
                read_private_version(&directory, ENROLLMENT_FILE, ENROLLMENT_LIMIT)
                    .map_err(ctx("record enrollment artifact"))?,
                "enrollment fixture",
            )?;
            let observer = ConfiguredObserver {
                directory,
                enrollment_digest: enrollment.digest,
                managed_enrollment: enrollment,
                client_authority: scope.client_authority_key,
                scope,
                authority,
                raw_authority,
                withdrawn: AtomicBool::new(false),
            };
            Ok(Self {
                temp,
                key,
                client_scope,
                observer,
            })
        }

        fn route() -> RouteVersion {
            RouteVersion {
                generation: 1,
                locator: GENESIS.into(),
            }
        }

        fn sign(&self, transcript: &[u8]) -> TestResult<Vec<u8>> {
            let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
            assert_eq!(
                self.key
                    .sign(transcript, &mut signature)
                    .map_err(ctx("sign fixture"))?,
                ML_DSA_87_SIGNATURE_BYTES
            );
            Ok(signature)
        }

        fn signed(&self, locator: &str) -> TestResult<SignedGenesisProof> {
            let scope = &self.observer.scope;
            let proof = HubGenesisProof {
                version: HUB_GENESIS_PROOF_VERSION,
                scope: scope.commitment().map_err(ctx("observer scope"))?,
                genesis_route: RouteVersion {
                    locator: locator.into(),
                    ..Self::route()
                },
                genesis_record: RECORD,
                owner_transport_key: scope.owner_transport_key,
                client_authority_key: scope.client_authority_key,
            };
            let transcript = proof.transcript(scope).map_err(ctx("genesis transcript"))?;
            Ok(SignedGenesisProof {
                signature: self.sign(&transcript)?,
                proof,
            })
        }

        fn write(&self, name: &str, bytes: &[u8]) -> TestResult {
            write_private(&self.temp.path().join(name), bytes)
        }

        fn replace(&self, name: &str, bytes: &[u8]) -> TestResult {
            self.write("replacement", bytes)?;
            fs::rename(
                self.temp.path().join("replacement"),
                self.temp.path().join(name),
            )
            .map_err(ctx("replace fixture file"))
        }
    }

    #[test]
    fn genesis_snapshot_binds_the_exact_publication() -> TestResult {
        let fixture = Fixture::new()?;
        let observer = &fixture.observer;
        assert!(observer.genesis_snapshot().is_err());

        let encoded = serde_json::to_vec(&fixture.signed(GENESIS)?)
            .map_err(ctx("encode signed genesis proof"))?;
        fixture.write(GENESIS_PROOF_FILE, &encoded)?;
        let selected = observer
            .genesis_snapshot()
            .map_err(ctx("select signed genesis proof"))?;
        let scope = &fixture.client_scope;
        let route = Fixture::route();
        let stamp = selected
            .matches_publication(observer, scope, &route, RECORD)
            .map_err(ctx("exact publication"))?;
        assert!(
            selected
                .genesis_stamp(observer)
                .is_ok_and(|expected| expected == stamp)
        );
        assert!(
            selected
                .matches_publication(observer, scope, &route, [10; 32])
                .is_err()
        );
        let mut wrong_scope = scope.clone();
        wrong_scope.recipient_node = "different-device".into();
        assert!(
            selected
                .matches_publication(observer, &wrong_scope, &route, RECORD)
                .is_err()
        );
        for other in [
            RouteVersion {
                locator: HUB.into(),
                ..route.clone()
            },
            RouteVersion {
                generation: 2,
                ..route
            },
        ] {
            assert!(
                selected
                    .matches_publication(observer, scope, &other, RECORD)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn replaced_genesis_artifacts_and_enrollment_end_a_running_request() -> TestResult {
        let fixture = Fixture::new()?;
        let observer = &fixture.observer;
        let mut signed = fixture.signed(GENESIS)?;
        let encoded = serde_json::to_vec(&signed).map_err(ctx("encode signed genesis proof"))?;
        fixture.write(GENESIS_PROOF_FILE, &encoded)?;
        let selected = observer
            .genesis_snapshot()
            .map_err(ctx("select signed genesis proof"))?;
        assert!(
            observer
                .artifact_current(GENESIS_PROOF_FILE, selected.version)
                .is_ok()
        );
        fixture.replace(GENESIS_PROOF_FILE, &encoded)?;
        assert!(
            observer
                .artifact_current(GENESIS_PROOF_FILE, selected.version)
                .is_err()
        );
        assert!(observer.genesis_snapshot().is_ok());

        signed.signature[0] ^= 1;
        let invalid = serde_json::to_vec(&signed).map_err(ctx("encode invalid genesis proof"))?;
        fixture.write(GENESIS_PROOF_FILE, &invalid)?;
        assert!(observer.genesis_snapshot().is_err());

        fixture.write(GENESIS_PROOF_FILE, &encoded)?;
        assert!(observer.genesis_snapshot().is_ok());
        fixture.replace(ENROLLMENT_FILE, b"protected enrollment fixture")?;
        assert!(observer.genesis_snapshot().is_err());
        assert!(observer.withdrawn.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn signed_records_of_the_other_lane_and_the_hub_address_are_refused() -> TestResult {
        let fixture = Fixture::new()?;
        let observer = &fixture.observer;
        let checkpoint = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: observer.scope.commitment().map_err(ctx("observer scope"))?,
            prior: None,
            owner_route: Fixture::route(),
            client_record: RECORD,
        };
        let transcript = checkpoint
            .transcript(&observer.scope)
            .map_err(ctx("checkpoint transcript"))?;
        let checkpoint = SignedCheckpoint {
            signature: fixture.sign(&transcript)?,
            checkpoint,
        };
        fixture.write(
            GENESIS_PROOF_FILE,
            &serde_json::to_vec(&checkpoint).map_err(ctx("encode signed checkpoint"))?,
        )?;
        assert!(observer.genesis_snapshot().is_err());

        let genesis = serde_json::to_vec(&fixture.signed(GENESIS)?)
            .map_err(ctx("encode signed genesis proof"))?;
        fixture.write(CHECKPOINT_FILE, &genesis)?;
        assert!(observer.candidate().is_err());

        let hub_address = serde_json::to_vec(&fixture.signed(HUB)?)
            .map_err(ctx("encode Hub address proof"))?;
        fixture.write(GENESIS_PROOF_FILE, &hub_address)?;
        assert!(observer.genesis_snapshot().is_err());
        Ok(())
    }
}
