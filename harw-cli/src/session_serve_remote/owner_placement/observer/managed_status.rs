//! Policy for the explicitly enabled managed Owner Status lane.

use std::sync::atomic::{AtomicBool, Ordering};
use std::{future::Future, pin::Pin, sync::Arc, time::Instant};

use harw_cloud_gateway::{
    owner_process_proof::managed_status::CurrentManagedStatus,
    owner_proof_exchange::{LocalManagedOwnerStatusPolicy, ManagedOwnerProofFreshness},
};
use harw_node_listener::{ListenerError, ManagedOwnerStatusHandler, ManagedStatusPublication};
use harw_node_transport::{NodeBody, owner_process_channel_binding_of};
use harw_protocol::{
    PortError, PortFuture,
    onion_rollover::{
        Digest, RouteScope, RouteVersion, hub_observer::managed_status::ManagedStatusStamp,
    },
};
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;

use super::super::{ConfiguredOwnerProof, ProofGate, pin_read, unavailable};
use super::{
    ArtifactVersion, CHECKPOINT_FILE, CHECKPOINT_LIMIT, ConfiguredObserver, ENROLLMENT_FILE,
    ENROLLMENT_LIMIT, PROOF_WINDOW, SignedCheckpoint, read_private_version, refusal,
    verify_candidate,
};

pub(in super::super) struct ManagedSnapshot {
    signed: SignedCheckpoint,
    version: ArtifactVersion,
}

impl ManagedSnapshot {
    pub(in super::super) fn managed_stamp(
        &self,
        observer: &ConfiguredObserver,
    ) -> Result<ManagedStatusStamp, PortError> {
        ManagedStatusStamp::from_checkpoint(&observer.scope, &self.signed.checkpoint)
            .map_err(|_| unavailable())
    }

    fn for_publication<'a>(
        &self,
        observer: &ConfiguredObserver,
        scope: &'a RouteScope,
        route: &'a RouteVersion,
        record: Digest,
    ) -> Result<CurrentManagedStatus<'a>, PortError> {
        observer
            .scope
            .matches_client(scope, observer.client_authority)
            .map_err(|_| unavailable())?;
        let checkpoint = &self.signed.checkpoint;
        if checkpoint.owner_route != *route || checkpoint.client_record != record {
            return Err(unavailable());
        }
        Ok(CurrentManagedStatus {
            client_scope: scope,
            client_authority: observer.client_authority,
            client_route: route,
            client_commit: record,
            expected_observer_checkpoint: self.managed_stamp(observer)?.observer_checkpoint(),
        })
    }
}

impl ConfiguredObserver {
    pub(super) fn current_managed_enrollment(&self) -> Result<(), PortError> {
        if self.withdrawn.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let same = read_private_version(&self.directory, ENROLLMENT_FILE, ENROLLMENT_LIMIT)
            .is_ok_and(|artifact| {
                artifact.is_some_and(|(_, version)| version == self.managed_enrollment)
            });
        if !same {
            self.withdrawn.store(true, Ordering::Release);
        }
        if self.withdrawn.load(Ordering::Acquire) {
            Err(unavailable())
        } else {
            Ok(())
        }
    }

    fn managed_snapshot(&self) -> Result<ManagedSnapshot, PortError> {
        self.current_managed_enrollment()?;
        let (bytes, version) =
            read_private_version(&self.directory, CHECKPOINT_FILE, CHECKPOINT_LIMIT)?
                .ok_or_else(unavailable)?;
        let signed: SignedCheckpoint = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        verify_candidate(&self.scope, &self.authority, &signed)?;
        // The signed Commit and exact checkpoint are mandatory even if the
        // previous successor path permitted older retained configurations.
        ManagedStatusStamp::from_checkpoint(&self.scope, &signed.checkpoint)
            .map_err(|_| unavailable())?;
        self.current_managed_enrollment()?;
        Ok(ManagedSnapshot { signed, version })
    }

    /// Either signed lane names its own artifact file.
    pub(super) fn artifact_current(
        &self,
        file: &'static str,
        expected: ArtifactVersion,
    ) -> Result<(), PortError> {
        self.current_managed_enrollment()?;
        let same = read_private_version(&self.directory, file, CHECKPOINT_LIMIT)?
            .is_some_and(|(_, version)| version == expected);
        if !same {
            return Err(unavailable());
        }
        self.current_managed_enrollment()
    }
}

pub(in super::super) async fn read_managed_snapshot(
    gate: &Arc<ProofGate>,
    observer: &Arc<ConfiguredObserver>,
) -> Result<ManagedSnapshot, PortError> {
    let gate = Arc::clone(gate);
    let observer = Arc::clone(observer);
    pin_read(move || {
        gate.current()?;
        let snapshot = observer.managed_snapshot()?;
        gate.current()?;
        Ok(snapshot)
    })
    .await
}

pub(in super::super) async fn confirm_managed_snapshot(
    gate: &Arc<ProofGate>,
    observer: &Arc<ConfiguredObserver>,
    selected: &ManagedSnapshot,
) -> Result<(), PortError> {
    refresh_snapshot(gate, observer, CHECKPOINT_FILE, selected.version).await
}

pub(super) async fn refresh_snapshot(
    gate: &Arc<ProofGate>,
    observer: &Arc<ConfiguredObserver>,
    file: &'static str,
    version: ArtifactVersion,
) -> Result<(), PortError> {
    let gate = Arc::clone(gate);
    let observer = Arc::clone(observer);
    pin_read(move || {
        gate.current()?;
        observer.artifact_current(file, version)?;
        gate.current()
    })
    .await
}

pub(super) struct ObserverFreshness {
    pub(super) gate: Arc<ProofGate>,
    pub(super) observer: Arc<ConfiguredObserver>,
    pub(super) file: &'static str,
    pub(super) version: ArtifactVersion,
    pub(super) retired: AtomicBool,
}

impl ManagedOwnerProofFreshness for ObserverFreshness {
    fn is_current(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && !self.observer.withdrawn.load(Ordering::Acquire)
            && !self.gate.pin.withdrawn.load(Ordering::Acquire)
            && !self.gate.peer_policy.stale.load(Ordering::Acquire)
    }

    fn refresh(&self) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if !self.is_current() {
                return Err(unavailable());
            }
            if refresh_snapshot(&self.gate, &self.observer, self.file, self.version)
                .await
                .is_err()
            {
                self.retired.store(true, Ordering::Release);
            }
            if self.is_current() {
                Ok(())
            } else {
                Err(unavailable())
            }
        })
    }
}

fn listener_unavailable() -> ListenerError {
    ListenerError::Host("managed owner status unavailable".into())
}

impl ManagedOwnerStatusHandler for ConfiguredOwnerProof {
    fn select_stamp<'a>(
        &'a self,
        publication: &'a ManagedStatusPublication,
    ) -> Pin<Box<dyn Future<Output = Result<ManagedStatusStamp, ListenerError>> + Send + 'a>> {
        Box::pin(async move {
            let observer = self.observer.as_ref().ok_or_else(listener_unavailable)?;
            if !publication.is_current() {
                return Err(listener_unavailable());
            }
            let selected = read_managed_snapshot(&self.gate, observer)
                .await
                .map_err(|_| listener_unavailable())?;
            selected
                .for_publication(
                    observer,
                    publication.client_scope(),
                    publication.active_route(),
                    publication.active_client_record(),
                )
                .map_err(|_| listener_unavailable())?;
            if !publication.is_current() {
                return Err(listener_unavailable());
            }
            selected
                .managed_stamp(observer)
                .map_err(|_| listener_unavailable())
        })
    }

    fn handle_proof<'a>(
        &'a self,
        request: Request<Incoming>,
        publication: &'a ManagedStatusPublication,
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
                let selected = read_managed_snapshot(&self.gate, observer).await?;
                let current = selected.for_publication(
                    observer,
                    publication.client_scope(),
                    publication.active_route(),
                    publication.active_client_record(),
                )?;
                if !publication.is_current() {
                    return Err(unavailable());
                }
                let freshness = ObserverFreshness {
                    gate: Arc::clone(&self.gate),
                    observer: Arc::clone(observer),
                    file: CHECKPOINT_FILE,
                    version: selected.version,
                    retired: AtomicBool::new(false),
                };
                let result = self
                    .signer
                    .handle_managed_observe(
                        request,
                        LocalManagedOwnerStatusPolicy {
                            scope: &observer.scope,
                            checkpoint: &selected.signed.checkpoint,
                            observer_key: &observer.raw_authority,
                            observer_signature: &selected.signed.signature,
                            current,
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
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    use aws_lc_rs::signature::{
        KeyPair, ML_DSA_87, ML_DSA_87_SIGNING, ParsedPublicKey, PqdsaKeyPair,
    };
    use harw_protocol::{
        channel::CLIENT_ONION_SERVICE,
        onion_rollover::{
            ML_DSA_87_SIGNATURE_BYTES, RolloverPlane, digest,
            hub_observer::{HUB_OBSERVER_VERSION, HubObserverCheckpoint, HubObserverScope},
        },
    };

    use super::*;
    use crate::{
        onion_rollover::PrivateDirectory,
        test_support::{TestResult, ctx, some_or},
    };

    fn write_private(path: &Path, bytes: &[u8]) -> TestResult {
        fs::write(path, bytes).map_err(ctx("write protected observer fixture"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("fixture file mode"))
    }

    #[test]
    fn managed_snapshot_refuses_wrong_publication_and_replaced_observer_artifact() -> TestResult {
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
            hub_onion: "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443".into(),
            observer_authority_id: "observer".into(),
            observer_authority_version: 1,
            observer_authority_key: digest(&raw_authority),
        };
        let route = RouteVersion {
            generation: 2,
            locator: "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443".into(),
        };
        let commit = [9; 32];
        let checkpoint = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: scope.commitment().map_err(ctx("observer scope"))?,
            prior: Some([8; 32]),
            owner_route: route.clone(),
            client_record: commit,
        };
        let enrollment_path = temp.path().join(ENROLLMENT_FILE);
        let checkpoint_path = temp.path().join(CHECKPOINT_FILE);
        let replacement_path = temp.path().join("replacement");
        write_private(&enrollment_path, b"protected enrollment fixture")?;
        let dir = PrivateDirectory::open(temp.path()).map_err(ctx("open observer directory"))?;
        let (_, enrollment) = some_or(
            read_private_version(&dir, ENROLLMENT_FILE, ENROLLMENT_LIMIT)
                .map_err(ctx("record enrollment artifact"))?,
            "enrollment fixture",
        )?;
        let observer = ConfiguredObserver {
            directory: dir,
            enrollment_digest: enrollment.digest,
            managed_enrollment: enrollment,
            client_authority: scope.client_authority_key,
            scope,
            authority,
            raw_authority,
            withdrawn: AtomicBool::new(false),
        };
        assert!(observer.managed_snapshot().is_err());

        let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
        let transcript = checkpoint
            .transcript(&observer.scope)
            .map_err(ctx("checkpoint transcript"))?;
        assert_eq!(
            key.sign(&transcript, &mut signature)
                .map_err(ctx("sign fixture"))?,
            ML_DSA_87_SIGNATURE_BYTES
        );
        let mut signed = SignedCheckpoint {
            checkpoint,
            signature,
        };
        let encoded = serde_json::to_vec(&signed).map_err(ctx("encode signed checkpoint"))?;
        write_private(&checkpoint_path, &encoded)?;
        let selected = observer
            .managed_snapshot()
            .map_err(ctx("select signed checkpoint"))?;
        assert!(
            selected
                .for_publication(&observer, &client_scope, &route, commit)
                .is_ok()
        );
        assert!(
            selected
                .for_publication(&observer, &client_scope, &route, [10; 32])
                .is_err()
        );
        let mut wrong_scope = client_scope.clone();
        wrong_scope.recipient_node = "different-device".into();
        assert!(
            selected
                .for_publication(&observer, &wrong_scope, &route, commit)
                .is_err()
        );
        let genesis = RouteVersion {
            generation: 1,
            ..route
        };
        assert!(
            selected
                .for_publication(&observer, &client_scope, &genesis, commit)
                .is_err()
        );

        write_private(&replacement_path, &encoded)?;
        fs::rename(&replacement_path, &checkpoint_path)
            .map_err(ctx("replace checkpoint with same bytes"))?;
        assert!(
            observer
                .artifact_current(CHECKPOINT_FILE, selected.version)
                .is_err()
        );
        assert!(observer.managed_snapshot().is_ok());

        signed.signature[0] ^= 1;
        write_private(
            &checkpoint_path,
            &serde_json::to_vec(&signed).map_err(ctx("encode invalid checkpoint"))?,
        )?;
        assert!(observer.managed_snapshot().is_err());
        write_private(&checkpoint_path, &encoded)?;
        write_private(&replacement_path, b"protected enrollment fixture")?;
        fs::rename(&replacement_path, &enrollment_path).map_err(ctx("replace exact enrollment"))?;
        assert!(observer.managed_snapshot().is_err());
        assert!(observer.withdrawn.load(Ordering::Acquire));
        Ok(())
    }
}
