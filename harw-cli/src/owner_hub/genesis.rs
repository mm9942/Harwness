//! Separately scoped observer proof for a Client route without a signed
//! Commit. It is a different record than the managed checkpoint and can
//! never satisfy a managed successor check. Its status source serves only
//! the genesis lane and ends with the first signed Commit.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_cloud_gateway::owner_ingress::{
    GenesisStatusEvidence, HubIngressError, ManagedStatusEvidence, ManagedStatusSource,
};
use harw_onion::OnionLocator;
use harw_protocol::onion_rollover::{
    Digest, ML_DSA_87_SIGNATURE_BYTES, RouteScope,
    hub_observer::{HubGenesisProof, HubObserverScope},
};
use harw_session_remote::rollover::VerifiedHubClientHistory;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::{
    managed_observer::WatchInput,
    observer_floor::{observer_authority, require_genesis_open},
};

const INVALID: &str = "Hub genesis proof does not match its independent enrollment";

/// Wire bytes alone authorize nothing. The Hub verifies the observer
/// signature and compares the anchor with its own replayed Client history.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SignedHubGenesisProof {
    pub(super) proof: HubGenesisProof,
    pub(super) signature: Vec<u8>,
}

impl SignedHubGenesisProof {
    /// Accept only the enrolled genesis of a history without any signed
    /// Commit. The returned locator grants no dial and no status by itself.
    pub(super) fn verify(
        &self,
        scope: &HubObserverScope,
        observer_key: &[u8],
        history: &VerifiedHubClientHistory,
    ) -> Result<OnionLocator, &'static str> {
        let transcript = self.proof.transcript(scope).map_err(|_| INVALID)?;
        if self.signature.len() != ML_DSA_87_SIGNATURE_BYTES {
            return Err(INVALID);
        }
        observer_authority(scope, observer_key)?
            .verify_sig(&transcript, &self.signature)
            .map_err(|_| INVALID)?;
        let route = &self.proof.genesis_route;
        let locator: OnionLocator = route.locator.parse().map_err(|_| INVALID)?;
        let hub: OnionLocator = scope.hub_onion.parse().map_err(|_| INVALID)?;
        if locator.to_string() != route.locator
            || locator.host() == hub.host()
            || history.uncommitted_genesis() != Some((self.proof.genesis_record, route))
        {
            return Err(INVALID);
        }
        Ok(locator)
    }
}

/// Evidence for one activation of an Owner without a signed Client Commit.
/// The managed and the static lane stay closed for this Owner.
pub(super) struct GenesisObserverSource {
    pub(super) signed: SignedHubGenesisProof,
    pub(super) proof_id: Digest,
    pub(super) scope: HubObserverScope,
    pub(super) client_scope: RouteScope,
    pub(super) observer_key: Arc<[u8]>,
    pub(super) history: VerifiedHubClientHistory,
    pub(super) retention: PathBuf,
    pub(super) watched: Vec<Arc<WatchInput>>,
    /// Never reset. Only a new full admission can open the lane again.
    pub(super) closed: AtomicBool,
    // Fields drop in order. Keep this last, so its receiver resolves only
    // after the evidence is gone.
    pub(super) _lease: oneshot::Sender<()>,
}

impl GenesisObserverSource {
    fn evidence(&self) -> Option<GenesisStatusEvidence> {
        let check_inputs = || self.watched.iter().all(|input| input.is_current());
        if !check_inputs() || require_genesis_open(&self.retention).is_err() {
            return None;
        }
        let proof = &self.signed.proof;
        let (genesis_record, genesis_route) = self
            .history
            .uncommitted_genesis()
            .filter(|anchor| *anchor == (proof.genesis_record, &proof.genesis_route))?;
        if !check_inputs() {
            return None;
        }
        Some(GenesisStatusEvidence {
            scope: self.scope.clone(),
            client_scope: self.client_scope.clone(),
            client_authority: self.scope.client_authority_key,
            proof: proof.clone(),
            genesis_route: genesis_route.clone(),
            genesis_record,
            proof_id: self.proof_id,
            observer_key: Arc::clone(&self.observer_key),
            observer_signature: self.signed.signature.clone(),
        })
    }
}

impl ManagedStatusSource for GenesisObserverSource {
    fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
        Err(HubIngressError::Forbidden)
    }

    fn current_genesis(&self) -> Result<GenesisStatusEvidence, HubIngressError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HubIngressError::Forbidden);
        }
        let Some(evidence) = self.evidence() else {
            if !self.closed.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    "Owner Hub closed the genesis status lane until a new full admission"
                );
            }
            return Err(HubIngressError::Forbidden);
        };
        // A parallel reader may have seen the end of the lane meanwhile.
        if self.closed.load(Ordering::Acquire) {
            return Err(HubIngressError::Forbidden);
        }
        Ok(evidence)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        path::Path,
    };

    use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, NodeIdentity, node_key_fingerprint};
    use harw_protocol::channel::CLIENT_ONION_SERVICE;
    use harw_protocol::onion_rollover::hub_observer::{
        HUB_GENESIS_PROOF_VERSION, HUB_OBSERVER_VERSION, HubObserverCheckpoint,
    };
    use harw_protocol::onion_rollover::{RolloverPlane, digest};
    use harw_session_remote::ConnectionProfile;
    use harw_session_remote::rollover::{LocatorAuthority, LocatorGeneration, RolloverEnrollment};
    use harw_types::NodeId;

    use super::*;
    use crate::owner_hub::observer_floor::{SignedHubObserverCheckpoint, close_genesis};
    use crate::test_support::{TestError, TestResult, ctx, some_or};

    const HUB: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:65535";
    const GENESIS: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const OTHER: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

    struct Fixture {
        client_scope: RouteScope,
        scope: HubObserverScope,
        history: VerifiedHubClientHistory,
        observer: PqdsaKeyPair,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let client = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).map_err(ctx("client key"))?;
            let observer =
                PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).map_err(ctx("observer key"))?;
            let owner_key = vec![1; ML_DSA_65_PUBLIC_KEY_LEN];
            let recipient = NodeIdentity {
                node_id: NodeId::try_from_str("phone").map_err(ctx("recipient node"))?,
                public_key: vec![2; ML_DSA_65_PUBLIC_KEY_LEN],
                key_ref: String::new(),
            };
            let client_scope = RouteScope {
                deployment: "deployment".into(),
                service: CLIENT_ONION_SERVICE.into(),
                plane: RolloverPlane::Client,
                node: "owner".into(),
                transport_fingerprint: some_or(node_key_fingerprint(&owner_key), "owner pin")?,
                tenant: "tenant".into(),
                recipient_node: "phone".into(),
                recipient_fingerprint: some_or(
                    node_key_fingerprint(&recipient.public_key),
                    "recipient pin",
                )?,
                enrollment_revision: 1,
                policy_revision: 1,
                authority_id: "client".into(),
                authority_version: 1,
            };
            let scope = HubObserverScope {
                deployment: "deployment".into(),
                client_scope: client_scope.commitment().map_err(ctx("client scope"))?,
                client_authority_key: digest(client.public_key().as_ref()),
                owner_node: "owner".into(),
                owner_transport_key: client_scope.transport_fingerprint,
                owner_process_key: [4; 32],
                hub_node: "hub".into(),
                hub_transport_key: [5; 32],
                hub_onion: HUB.into(),
                observer_authority_id: "observer".into(),
                observer_authority_version: 1,
                observer_authority_key: digest(observer.public_key().as_ref()),
            };
            let profile = ConnectionProfile::from_json(
                &serde_json::json!({
                    "version": 1,
                    "label": "genesis fixture",
                    "server_node_id": "owner",
                    "server_public_key_hex": data_encoding::HEXLOWER.encode(&owner_key),
                    "onion": GENESIS,
                })
                .to_string(),
            )
            .map_err(ctx("client profile"))?;
            let authority = LocatorAuthority::from_trusted_key(
                "client".into(),
                1,
                client.public_key().as_ref().to_vec(),
            )
            .map_err(ctx("client authority"))?;
            let history = RolloverEnrollment::from_trusted_profile(
                client_scope.clone(),
                &profile,
                &recipient,
                authority,
                LocatorGeneration::FIRST,
            )
            .and_then(|enrollment| enrollment.verify_hub_observer_history(None))
            .map_err(ctx("genesis history"))?;
            Ok(Self {
                client_scope,
                scope,
                history,
                observer,
            })
        }

        fn proof(&self) -> TestResult<HubGenesisProof> {
            let (genesis_record, route) =
                some_or(self.history.uncommitted_genesis(), "genesis route")?;
            Ok(HubGenesisProof {
                version: HUB_GENESIS_PROOF_VERSION,
                scope: self.scope.commitment().map_err(ctx("observer scope"))?,
                genesis_route: route.clone(),
                genesis_record,
                owner_transport_key: self.scope.owner_transport_key,
                client_authority_key: self.scope.client_authority_key,
            })
        }

        fn sign(&self, message: &[u8]) -> TestResult<Vec<u8>> {
            let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
            let size = self
                .observer
                .sign(message, &mut signature)
                .map_err(ctx("observer signature"))?;
            signature.truncate(size);
            Ok(signature)
        }

        fn signed(&self, proof: HubGenesisProof) -> TestResult<SignedHubGenesisProof> {
            let message = proof
                .transcript(&self.scope)
                .map_err(ctx("genesis transcript"))?;
            Ok(SignedHubGenesisProof {
                signature: self.sign(&message)?,
                proof,
            })
        }

        fn accepts(&self, signed: &SignedHubGenesisProof) -> bool {
            signed
                .verify(
                    &self.scope,
                    self.observer.public_key().as_ref(),
                    &self.history,
                )
                .is_ok_and(|locator| locator.to_string() == GENESIS)
        }

        /// The source of one admission that saw an absent Client history.
        fn source(
            self,
            retention: &Path,
            history_file: &Path,
        ) -> TestResult<(GenesisObserverSource, oneshot::Receiver<()>)> {
            let signed = self.signed(self.proof()?)?;
            let (bytes, watch) =
                WatchInput::read_optional(history_file, 8).map_err(ctx("absent history"))?;
            assert!(bytes.is_none());
            let (lease, released) = oneshot::channel();
            let source = GenesisObserverSource {
                proof_id: signed
                    .proof
                    .commitment(&self.scope)
                    .map_err(ctx("genesis proof id"))?,
                signed,
                scope: self.scope,
                client_scope: self.client_scope,
                observer_key: self.observer.public_key().as_ref().into(),
                history: self.history,
                retention: retention.into(),
                watched: vec![Arc::new(watch)],
                closed: AtomicBool::new(false),
                _lease: lease,
            };
            Ok((source, released))
        }
    }

    fn private_directories(root: &Path) -> TestResult<(PathBuf, PathBuf)> {
        let directories = (root.join("inputs"), root.join("retention"));
        for path in [&directories.0, &directories.1] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(ctx("fixture directory"))?;
        }
        Ok(directories)
    }

    #[test]
    fn genesis_proof_binds_the_exact_enrolled_anchor() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(fixture.accepts(&fixture.signed(fixture.proof()?)?));

        // Validly signed, but not the anchor of this Client history.
        let mut proof = fixture.proof()?;
        proof.genesis_record = [9; 32];
        assert!(!fixture.accepts(&fixture.signed(proof)?));
        for locator in [OTHER, HUB] {
            let mut proof = fixture.proof()?;
            proof.genesis_route.locator = locator.into();
            assert!(!fixture.accepts(&fixture.signed(proof)?));
        }

        // Changed after signing, or outside the enrolled observer scope.
        let changes: [fn(&mut HubGenesisProof); 5] = [
            |proof| proof.scope = [9; 32],
            |proof| proof.owner_transport_key = [9; 32],
            |proof| proof.client_authority_key = [9; 32],
            |proof| proof.genesis_route.generation = 2,
            |proof| proof.version = 2,
        ];
        for change in changes {
            let mut signed = fixture.signed(fixture.proof()?)?;
            change(&mut signed.proof);
            assert!(!fixture.accepts(&signed));
        }
        let mut signed = fixture.signed(fixture.proof()?)?;
        *signed
            .signature
            .first_mut()
            .ok_or(TestError::Missing("fixture signature"))? ^= 1;
        assert!(!fixture.accepts(&signed));
        Ok(())
    }

    #[test]
    fn genesis_and_managed_records_are_not_interchangeable() -> TestResult {
        let fixture = Fixture::new()?;
        let proof = fixture.proof()?;
        let checkpoint = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: proof.scope,
            prior: None,
            owner_route: proof.genesis_route.clone(),
            client_record: proof.genesis_record,
        };
        let message = checkpoint
            .transcript(&fixture.scope)
            .map_err(ctx("checkpoint transcript"))?;
        let signature = fixture.sign(&message)?;
        let crossed = SignedHubGenesisProof {
            proof,
            signature: signature.clone(),
        };
        assert!(!fixture.accepts(&crossed));

        let genesis = serde_json::to_vec(&fixture.signed(fixture.proof()?)?)
            .map_err(ctx("genesis encoding"))?;
        assert!(serde_json::from_slice::<SignedHubObserverCheckpoint>(&genesis).is_err());
        let managed = serde_json::to_vec(&SignedHubObserverCheckpoint {
            checkpoint,
            signature,
        })
        .map_err(ctx("checkpoint encoding"))?;
        assert!(serde_json::from_slice::<SignedHubGenesisProof>(&managed).is_err());
        Ok(())
    }

    #[test]
    fn the_first_history_file_ends_the_genesis_source_for_good() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
        let (inputs, retention) = private_directories(root.path())?;
        let history_file = inputs.join("history.json");
        let fixture = Fixture::new()?;
        let expected = fixture.proof()?;
        let (source, mut released) = fixture.source(&retention, &history_file)?;

        assert!(source.current().is_err());
        let evidence = source.current_genesis().map_err(ctx("genesis evidence"))?;
        assert!(evidence.proof == expected);
        assert!(evidence.genesis_route == expected.genesis_route);
        assert_eq!(evidence.genesis_record, expected.genesis_record);
        assert_eq!(evidence.proof_id, source.proof_id);
        assert_eq!(evidence.client_authority, source.scope.client_authority_key);

        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&history_file)
            .map_err(ctx("first history"))?;
        assert!(source.current_genesis().is_err());
        fs::remove_file(&history_file).map_err(ctx("remove history"))?;
        assert!(source.watched.iter().all(|input| input.is_current()));
        assert!(source.current_genesis().is_err());
        assert!(source.current().is_err());

        // The next admission waits until this source is gone.
        assert!(matches!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(source);
        assert!(matches!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        Ok(())
    }

    #[test]
    fn the_commit_marker_ends_the_genesis_source() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
        let (inputs, retention) = private_directories(root.path())?;
        let (source, _released) = Fixture::new()?.source(&retention, &inputs.join("history.json"))?;
        assert!(source.current_genesis().is_ok());
        close_genesis(&retention, &source.scope, [8; 32]).map_err(ctx("close genesis"))?;
        assert!(source.current_genesis().is_err());
        assert!(source.closed.load(Ordering::Acquire));
        Ok(())
    }
}
