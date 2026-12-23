//! Opt-in lifecycle check with an isolated Arti publisher and client.

use std::{future::Future, num::NonZeroU64, os::unix::fs::DirBuilderExt, pin::Pin, task::Poll};

use harw_node_listener::internal::{
    AgentInternalIntake, InternalPeerAdmission, InternalRemoteToolsHandler,
};
use harw_node_transport::{TranscriptWrappedSigner, node_key_fingerprint};
use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
use harw_onion::{
    OnionAggregateLimits, OnionClient, OnionClientConfig, OnionPlane, OnionServer,
    OnionServerConfig, OnionServiceId, OnionServiceManager, OnionServiceSpec, OnionSupervisor,
};
use harw_session_remote::ConnectCancellation;
use harw_session_remote::internal::{InternalConnector, InternalProfile};
use harw_session_ws::codec::CloseReason;
use tokio::sync::{Mutex, oneshot};

use super::*;

#[path = "live_internal_rollover.rs"]
mod signed_rollover;

const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);
const TASK_TIMEOUT: Duration = Duration::from_secs(5);

fn service_node(name: &str) -> TestResult<LocalNode> {
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
        .map_err(|_| "could not generate fixture service key")?;
    let identity = NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: "test-only/internal".into(),
    };
    Ok(LocalNode::new(
        identity,
        Arc::new(TranscriptWrappedSigner::for_service(TestSigner { key })),
    ))
}

type HandlerStart = (
    oneshot::Sender<Arc<InternalPeerAdmission>>,
    oneshot::Receiver<()>,
);

struct HoldAdmission(Mutex<Option<HandlerStart>>);

impl InternalRemoteToolsHandler for HoldAdmission {
    fn serve(
        &self,
        admission: InternalPeerAdmission,
        socket: WebSocketStream<UpgradedIo>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let start = self.0.lock().await.take();
            if let Some((entered, stop)) = start
                && entered.send(Arc::new(admission)).is_ok()
            {
                let _ = stop.await;
            }
            drop(socket);
        })
    }
}

async fn check_retirement(
    publisher: &OnionSupervisor,
    connector: &InternalConnector,
    profile: &InternalProfile,
    server: &AgentInternalIntake,
    agent: &LocalNode,
    key: [u8; 32],
    (entered, stop): (
        oneshot::Receiver<Arc<InternalPeerAdmission>>,
        oneshot::Sender<()>,
    ),
) -> TestResult {
    let publication = publisher
        .wait_published(NETWORK_TIMEOUT)
        .await
        .ok_or("temporary internal Onion service did not publish")?;
    let cancel = ConnectCancellation::new();
    let transport = connector
        .connect(profile, b"upgrade-owner-lifetime", NETWORK_TIMEOUT, &cancel)
        .await?;
    assert_eq!(transport.publication_generation(), publication.generation());
    let mut socket = transport.upgrade_remote_tools(&cancel).await?;
    let admission = tokio::time::timeout(TASK_TIMEOUT, entered).await??;
    assert_eq!(admission.node_id(), agent.node_id());
    assert_eq!(admission.key_fingerprint(), key);
    assert_eq!(
        admission.publication().generation(),
        publication.generation()
    );
    assert!(
        admission.is_live(),
        "the upgraded task owns a live admission"
    );

    let (finish_work, work) = oneshot::channel::<()>();
    let admitted_work = async {
        tokio::select! {
            reason = admission.retired() => Some(reason),
            _ = work => None,
        }
    };
    tokio::pin!(admitted_work);
    std::future::poll_fn(|cx| {
        assert!(admitted_work.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    stop.send(())
        .map_err(|_| "upgraded application ended before the stop signal")?;

    assert_eq!(
        tokio::time::timeout(TASK_TIMEOUT, admitted_work).await?,
        Some(CloseReason::Draining),
    );
    drop(finish_work);
    assert!(!admission.is_live());
    assert_eq!(
        tokio::time::timeout(TASK_TIMEOUT, admission.retired()).await?,
        CloseReason::Draining,
    );
    assert!(
        publication.is_live(),
        "the publisher must outlive the handler"
    );
    assert!(server.admits_peer_pin(agent.node_id(), key));
    assert!(
        matches!(
            tokio::time::timeout(TASK_TIMEOUT, socket.next()).await?,
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ),
        "the retired application retained its WebSocket"
    );
    Ok(())
}

#[ignore = "requires explicit fixture opt-in and a real disposable Arti connection"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_internal_upgrade_owner_drop_retires_held_work() -> TestResult {
    if std::env::var("HARW_TEST_LIVE_INTERNAL_ONION").as_deref() != Ok("1") {
        return Err("set HARW_TEST_LIVE_INTERNAL_ONION=1 to run this disposable fixture".into());
    }
    let fixture = tempfile::tempdir()?;
    let path = |name| fixture.path().join(name);
    for name in [
        "server-state",
        "server-cache",
        "client-state",
        "client-cache",
    ] {
        std::fs::DirBuilder::new().mode(0o700).create(path(name))?;
    }

    let agent = service_node("fixture-tool-agent")?;
    let key =
        node_key_fingerprint(&agent.identity.public_key).ok_or("invalid fixture agent key")?;
    let processor = service_node("fixture-tool-processor")?;
    let id = OnionServiceId::new("fixture-internal-tools")?;
    let mut config = OnionServerConfig::new(path("server-state"), path("server-cache"));
    let locator = OnionServer::provision_identity(&config)?;
    config.expected_locator = Some(locator.clone());
    let version = LocatorVersion::new(LocatorGeneration::FIRST, locator);
    let profile = InternalProfile::new(
        id.clone(),
        version.clone(),
        processor.identity.node_id.clone(),
        processor.identity.public_key.clone(),
        NonZeroU64::MIN,
    )?;

    let (ready, entered) = oneshot::channel();
    let (stop, halted) = oneshot::channel();
    let exact_agent = agent.identity.node_id.clone();
    let server = AgentInternalIntake::new(
        id.clone(),
        version,
        processor,
        None,
        [(exact_agent.clone(), agent.identity.public_key.clone())],
        move |node, fingerprint| node == &exact_agent && fingerprint == key,
    )?
    .with_remote_tools(Arc::new(HoldAdmission(Mutex::new(Some((ready, halted))))));
    let manager = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: config.limits.max_circuits,
            streams: config.limits.max_streams,
        },
        [OnionServiceSpec {
            id: id.clone(),
            plane: OnionPlane::Internal,
            locator_generation: LocatorGeneration::FIRST,
            config,
        }],
    )?;
    let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        path("client-state"),
        path("client-cache"),
    ))?);
    let connector = InternalConnector::new(agent.clone(), client);
    let intake = server.clone();
    let publisher = manager.start(
        &id,
        |_| {},
        move |stream| {
            let intake = intake.clone();
            async move {
                let _ = intake.serve_onion(stream, TASK_TIMEOUT).await;
            }
        },
    )?;
    let result = check_retirement(
        &publisher,
        &connector,
        &profile,
        &server,
        &agent,
        key,
        (entered, stop),
    )
    .await;
    publisher.stop_and_join().await;
    result
}
