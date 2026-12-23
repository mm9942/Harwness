//! Read-only fetch of the signed history from an independently pinned
//! recovery service. The service proves only its own node key. The result
//! changes no pin and still has to pass [`MountedRollover::recover_from_chain`].

use std::time::Duration;

use harw_node_transport::{
    ClientOptions, LocalNode, NodeTransportClient, PinnedPeers, TranscriptWrappedVerifier,
    empty_body, node_key_fingerprint,
};
use harw_onion::IsolationScope;
use harw_protocol::onion_rollover::recovery_path;
use http::{HeaderValue, Request, StatusCode, header};
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use hyper::body::Incoming;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;

use super::{MountedRollover, Result, RolloverError, by_deadline};
use crate::connector::node_failure;
use crate::rollover::{MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle};
use crate::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectStage, ConnectionProfile,
    OnionConnector,
};

const BOOTSTRAP_BUDGET: Duration = Duration::from_secs(120);
const DIAL_BUDGET: Duration = Duration::from_secs(120);
const HANDSHAKE_BUDGET: Duration = Duration::from_secs(30);
const ISOLATION: &[u8] = b"harw.rollover.recovery-fetch/v1\0";

impl MountedRollover {
    /// Check an independently pinned recovery service against this
    /// enrollment. It must be a separate Onion service with its own node and
    /// key, and it may offer no other route. No network is used.
    ///
    /// # Errors
    /// [`RolloverError::Scope`] for an unsuitable service, or the failure of
    /// reading the local route pin.
    pub fn check_recovery_endpoint(&self, endpoint: &ConnectionProfile) -> Result<()> {
        let onion = endpoint.onion().ok_or(RolloverError::Scope)?;
        let fingerprint =
            node_key_fingerprint(endpoint.public_key()).ok_or(RolloverError::Scope)?;
        let node = endpoint.node_id().as_str();
        if endpoint.direct_addr().is_some()
            || endpoint.admin_url().is_some()
            || endpoint.owner_status_hub().is_some()
            || node == self.scope.node
            || node == self.scope.recipient_node
            || fingerprint == self.scope.transport_fingerprint
            || fingerprint == self.scope.recipient_fingerprint
        {
            return Err(RolloverError::Scope);
        }
        let genesis = crate::rollover::locator(&self.store.enrollment().root)?;
        let current = self.store.current()?;
        if onion.host() == genesis.locator().host()
            || onion.host() == current.active().locator().host()
        {
            return Err(RolloverError::Scope);
        }
        Ok(())
    }

    /// Fetch this recipient's signed history once over an already dialed
    /// stream. It changes no pin and never retries.
    ///
    /// # Errors
    /// [`RolloverError::Unsupported`] when the service has no history for this
    /// recipient, otherwise the failed check or connection.
    pub async fn fetch_recovery_over<I>(
        &self,
        io: I,
        local: &LocalNode,
        endpoint: &ConnectionProfile,
        handshake_timeout: Duration,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<RecoveryBundle>
    where
        I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.check_recovery_fetch(local, endpoint)?;
        let path = recovery_path(self.scope.commitment()?);
        by_deadline(deadline, cancellation, async {
            let mut pins = PinnedPeers::new();
            pins.pin(endpoint.node_id().clone(), endpoint.public_key().to_vec())
                .map_err(|_| RolloverError::Scope)?;
            let verifier = TranscriptWrappedVerifier::new(pins);
            let options = ClientOptions {
                handshake_timeout,
                ..ClientOptions::default()
            };
            let mut transport = NodeTransportClient::connect_over(
                io,
                local,
                endpoint.node_id(),
                &verifier,
                &options,
            )
            .await
            .map_err(node_failure)?;
            let request = Request::get(path)
                .header(header::HOST, "localhost")
                .body(empty_body())
                .map_err(|_| RolloverError::Invalid)?;
            let response = transport
                .send_request(request)
                .await
                .map_err(|_| interrupted())?;
            let bundle = decode_recovery(response).await?;
            if bundle
                .transitions()
                .iter()
                .any(|(offer, _)| offer.offer.scope != self.scope)
            {
                return Err(RolloverError::Scope);
            }
            Ok(bundle)
        })
        .await
    }

    /// Dial the pinned service on its own circuit group with the connector's
    /// existing Arti owner and fetch the history. Onion only, no fallback.
    ///
    /// # Errors
    /// As [`Self::fetch_recovery_over`], or the failed Onion dial.
    pub async fn fetch_recovery(
        &self,
        connector: &OnionConnector,
        local: &LocalNode,
        endpoint: &ConnectionProfile,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<RecoveryBundle> {
        self.check_recovery_fetch(local, endpoint)?;
        let locator = endpoint.onion().ok_or(RolloverError::Scope)?;
        let isolation = Self::recovery_isolation(endpoint)?;
        let client = connector.onion_client_owner();
        let io = by_deadline(deadline, cancellation, async {
            Box::pin(client.dial_isolated_retaining_client_before(
                locator,
                isolation,
                BOOTSTRAP_BUDGET,
                DIAL_BUDGET,
                deadline,
            ))
            .await
            .map_err(|error| RolloverError::from(ConnectFailure::from_onion(error)))
        })
        .await?;
        self.fetch_recovery_over(
            io,
            local,
            endpoint,
            HANDSHAKE_BUDGET,
            deadline,
            cancellation,
        )
        .await
    }

    /// Circuit group of one pinned recovery service, for callers that dial
    /// with their own Onion client.
    ///
    /// # Errors
    /// The profile has no usable node key.
    pub fn recovery_isolation(endpoint: &ConnectionProfile) -> Result<IsolationScope> {
        let fingerprint =
            node_key_fingerprint(endpoint.public_key()).ok_or(RolloverError::Scope)?;
        let mut label = ISOLATION.to_vec();
        label.extend(fingerprint);
        IsolationScope::from_label(&label).map_err(|_| RolloverError::Invalid)
    }

    fn check_recovery_fetch(&self, local: &LocalNode, endpoint: &ConnectionProfile) -> Result<()> {
        if !self.matches_recipient(&local.identity) {
            return Err(RolloverError::Scope);
        }
        self.check_recovery_endpoint(endpoint)
    }
}

async fn decode_recovery(response: http::Response<Incoming>) -> Result<RecoveryBundle> {
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => return Err(RolloverError::Unsupported),
        // A redirect is refused like every other answer and never followed.
        _ => return Err(RolloverError::Probe),
    }
    if response.headers().get(header::CONTENT_TYPE)
        != Some(&HeaderValue::from_static("application/json"))
    {
        return Err(RolloverError::Probe);
    }
    let body = Limited::new(response.into_body(), MAX_RECOVERY_BUNDLE_BYTES)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                RolloverError::Capacity
            } else {
                interrupted()
            }
        })?;
    if body.trailers().is_some() {
        return Err(RolloverError::Probe);
    }
    RecoveryBundle::from_json(&body.to_bytes())
}

fn interrupted() -> RolloverError {
    ConnectFailure::new(ConnectStage::RolloverProbe, ConnectFailureKind::Unavailable).into()
}

#[cfg(all(test, unix, feature = "onion-vpn"))]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use bytes::Bytes;
    use harw_node_transport::{
        ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, NodeTransportServer, ServerOptions,
        SignFuture, SignerError, TranscriptWrappedSigner,
    };
    use harw_protocol::channel::CLIENT_ONION_SERVICE;
    use harw_protocol::onion_rollover::{Digest, RolloverPlane, RouteScope};
    use harw_types::NodeId;
    use http_body_util::Full;

    use super::*;
    use crate::rollover::tests::{TestResult, signed_abort, signed_offer};
    use crate::rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, PinCheckpoint, PinMount,
        RolloverEnrollment, RoutePinStore,
    };
    use crate::{OnionConnectBudgets, PlatformRolloverCarrier};

    const SERVER_ONION: &str =
        "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const CANDIDATE: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const RECOVERY_ONION: &str =
        "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    struct SeedSigner(PqdsaKeyPair);

    impl NodeSigner for SeedSigner {
        fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
            Box::pin(async move {
                let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
                let written = self
                    .0
                    .sign(transcript, &mut signature)
                    .map_err(|_| SignerError::new("fixture signer failed"))?;
                signature.truncate(written);
                Ok(signature)
            })
        }
    }

    fn node(name: &str, seed: u8) -> TestResult<LocalNode> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
            .map_err(|_| "fixture node seed")?;
        Ok(LocalNode::new(
            NodeIdentity {
                node_id: NodeId::try_from_str(name)?,
                key_ref: format!("fixture/{name}"),
                public_key: key.public_key().as_ref().to_vec(),
            },
            Arc::new(TranscriptWrappedSigner::new(SeedSigner(key))),
        ))
    }

    fn document(node: &LocalNode, onion: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "label": "fixture",
            "server_node_id": node.node_id().as_str(),
            "server_public_key_hex": hex::encode(&node.identity.public_key),
            "onion": onion,
        })
    }

    fn profile(node: &LocalNode, onion: &str) -> TestResult<ConnectionProfile> {
        Ok(ConnectionProfile::from_json(
            &document(node, onion).to_string(),
        )?)
    }

    #[derive(Default)]
    struct TestFloor(Mutex<Option<PinCheckpoint>>);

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

    struct Fixture {
        _directory: tempfile::TempDir,
        mounted: MountedRollover,
        device: LocalNode,
        server: LocalNode,
        recovery: LocalNode,
        history: Vec<u8>,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let device = node("device", 1)?;
            let server = node("node", 2)?;
            let recovery = node("recovery", 3)?;
            let signer = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
            let authority = LocatorAuthority::from_trusted_key(
                "locator-authority".into(),
                1,
                signer.public_key().as_ref().to_vec(),
            )?;
            let fingerprint = |node: &LocalNode| -> TestResult<Digest> {
                Ok(node_key_fingerprint(&node.identity.public_key).ok_or("fixture key")?)
            };
            let scope = RouteScope {
                deployment: "deployment".into(),
                service: CLIENT_ONION_SERVICE.into(),
                plane: RolloverPlane::Client,
                node: "node".into(),
                transport_fingerprint: fingerprint(&server)?,
                tenant: "tenant".into(),
                recipient_node: "device".into(),
                recipient_fingerprint: fingerprint(&device)?,
                enrollment_revision: 1,
                policy_revision: 1,
                authority_id: "locator-authority".into(),
                authority_version: 1,
            };
            let enrollment = RolloverEnrollment::from_trusted_profile(
                scope,
                &profile(&server, SERVER_ONION)?,
                &device.identity,
                authority,
                LocatorGeneration::FIRST,
            )?;
            let mut peers = PinnedPeers::new();
            peers.pin_identity(&server.identity)?;
            let directory = tempfile::tempdir()?;
            let (_, mounted) = PlatformRolloverCarrier::mount(
                &directory.path().join("rollover"),
                enrollment.clone(),
                Arc::new(TestFloor::default()),
                PinMount::ProvisionIfAbsent,
                device.clone(),
                Arc::new(TranscriptWrappedVerifier::new(peers)),
                Default::default(),
                OnionConnectBudgets::default(),
            )?;
            let offer = signed_offer(
                &enrollment,
                &mounted.store.current()?,
                2,
                CANDIDATE,
                &signer,
            )?;
            let abort = signed_abort(&offer, &signer)?;
            Ok(Self {
                _directory: directory,
                mounted,
                device,
                server,
                recovery,
                history: RecoveryBundle::to_json(&[(offer, abort)])?,
            })
        }

        fn answer(&self, status: StatusCode, body: Vec<u8>) -> TestResult<Answer> {
            Ok(Answer {
                path: recovery_path(self.mounted.scope.commitment()?),
                status,
                content_type: "application/json",
                body: body.into(),
            })
        }

        /// One request to a real pinned node transport server.
        async fn fetch(
            &self,
            endpoint: &ConnectionProfile,
            answer: Answer,
        ) -> TestResult<Result<RecoveryBundle>> {
            let mut peers = PinnedPeers::new();
            peers.pin_identity(&self.device.identity)?;
            let transport = NodeTransportServer::new(
                self.recovery.clone(),
                Arc::new(TranscriptWrappedVerifier::new(peers)),
                ServerOptions::default(),
            )?;
            let (client, server) = tokio::io::duplex(64 * 1024);
            let serving = tokio::spawn(async move {
                let _ = transport
                    .serve_io(server, answer, Duration::from_secs(5))
                    .await;
            });
            let result = self
                .mounted
                .fetch_recovery_over(
                    client,
                    &self.device,
                    endpoint,
                    Duration::from_secs(5),
                    Instant::now() + Duration::from_secs(20),
                    &ConnectCancellation::new(),
                )
                .await;
            serving.abort();
            Ok(result)
        }
    }

    #[derive(Clone)]
    struct Answer {
        path: String,
        status: StatusCode,
        content_type: &'static str,
        body: Bytes,
    }

    impl tower_service::Service<Request<Incoming>> for Answer {
        type Response = http::Response<Full<Bytes>>;
        type Error = Infallible;
        type Future = std::future::Ready<std::result::Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: Request<Incoming>) -> Self::Future {
            let mut response = http::Response::new(Full::new(self.body.clone()));
            *response.status_mut() = self.status;
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(self.content_type),
            );
            headers.insert(header::LOCATION, HeaderValue::from_static("/elsewhere"));
            if request.uri().to_string() != self.path {
                *response.status_mut() = StatusCode::BAD_REQUEST;
            }
            std::future::ready(Ok(response))
        }
    }

    #[tokio::test]
    async fn only_this_recipients_history_is_fetched_and_no_failure_moves_the_pin() -> TestResult {
        let fixture = Fixture::new()?;
        let before = fixture.mounted.store.current()?.checkpoint();
        let endpoint = profile(&fixture.recovery, RECOVERY_ONION)?;
        let own = fixture.answer(StatusCode::OK, fixture.history.clone())?;
        let fetched = fixture.fetch(&endpoint, own.clone()).await??;
        assert!(RecoveryBundle::to_json(fetched.transitions())? == fixture.history);

        let (foreign, signer) = crate::rollover::tests::fixture()?;
        let directory = tempfile::tempdir()?;
        let store = RoutePinStore::provision(&directory.path().join("pins"), foreign.clone())?;
        let offer = signed_offer(&foreign, &store.current()?, 2, CANDIDATE, &signer)?;
        let abort = signed_abort(&offer, &signer)?;
        let foreign = RecoveryBundle::to_json(&[(offer, abort)])?;
        let mut text = own.clone();
        text.content_type = "text/plain";
        for (answer, expected) in [
            (
                fixture.answer(StatusCode::OK, foreign)?,
                RolloverError::Scope,
            ),
            (
                fixture.answer(StatusCode::NOT_FOUND, Vec::new())?,
                RolloverError::Unsupported,
            ),
            (
                fixture.answer(StatusCode::FOUND, fixture.history.clone())?,
                RolloverError::Probe,
            ),
            (
                fixture.answer(StatusCode::OK, vec![b' '; MAX_RECOVERY_BUNDLE_BYTES + 1])?,
                RolloverError::Capacity,
            ),
            (text, RolloverError::Probe),
        ] {
            let Err(error) = fixture.fetch(&endpoint, answer).await? else {
                return Err("an unusable answer was accepted".into());
            };
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected)
            );
            assert!(fixture.mounted.store.current()?.checkpoint() == before);
        }

        // The right node name with another key is not the pinned service.
        let impostor = profile(&node("recovery", 4)?, RECOVERY_ONION)?;
        assert!(matches!(
            fixture.fetch(&impostor, own).await?,
            Err(RolloverError::Connect(error))
                if error.kind() == ConnectFailureKind::PinMismatch
        ));
        assert!(fixture.mounted.store.current()?.checkpoint() == before);
        Ok(())
    }

    #[test]
    fn a_recovery_service_is_separate_from_both_enrolled_nodes() -> TestResult {
        let fixture = Fixture::new()?;
        let check = |value: &serde_json::Value| -> TestResult<Result<()>> {
            let endpoint = ConnectionProfile::from_json(&value.to_string())?;
            Ok(fixture.mounted.check_recovery_endpoint(&endpoint))
        };
        let valid = document(&fixture.recovery, RECOVERY_ONION);
        check(&valid)??;
        let mut direct = valid.clone();
        direct["endpoint"] = "192.0.2.1:443".into();
        let mut admin = valid.clone();
        admin["admin_url"] = "https://admin.example.org".into();
        let mut no_onion = direct.clone();
        no_onion["onion"] = serde_json::Value::Null;
        for refused in [
            direct,
            admin,
            no_onion,
            document(&node("node", 3)?, RECOVERY_ONION),
            document(&node("device", 3)?, RECOVERY_ONION),
            document(&node("recovery", 2)?, RECOVERY_ONION),
            document(&node("recovery", 1)?, RECOVERY_ONION),
            document(&fixture.recovery, SERVER_ONION),
            document(&fixture.recovery, &SERVER_ONION.replace(":443", ":444")),
            document(&fixture.server, SERVER_ONION),
        ] {
            assert!(matches!(check(&refused)?, Err(RolloverError::Scope)));
        }
        Ok(())
    }
}
