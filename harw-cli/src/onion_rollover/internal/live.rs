//! Exercise the installed Agent controller with a live Client attachment.
//! Only the temporary peer, service signers and harmless Client turn are
//! fixtures. The peer never owns the controller signer or writes its journal.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::{LocalNode, NodeIdentity};
use harw_onion::{
    OnionAggregateLimits, OnionClient, OnionClientConfig, OnionPlane, OnionPublication,
    OnionPublisherStatus, OnionServiceManager, OnionServiceSpec,
};
use harw_protocol::onion_rollover::CommittedAck;
use tokio::time::{Instant, timeout, timeout_at};

use super::{AgentProbeRun, AgentProbeTrial, PUBLICATION_BUDGET};
use crate::session_listener::{InitialOnionDispatch, wait_for_initial_onion_pair};

mod client;
mod fixture;
mod recipient;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const DIAL: Duration = Duration::from_secs(180);
const RPC: Duration = Duration::from_secs(15);
const DRAIN_MS: u64 = 30_000;

fn private_root() -> TestResult<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?)
}

fn primary_publication(run: &AgentProbeRun) -> TestResult<OnionPublication> {
    match run.initial_status().borrow().clone() {
        OnionPublisherStatus::Published(publication) if publication.is_live() => Ok(publication),
        _ => Err("Internal predecessor not live after pair release".into()),
    }
}

#[ignore = "requires HARW_TEST_LIVE_INTERNAL_ONION=1 and three disposable Tor publishers"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_internal_cutover_preserves_one_client_job_and_cursor() -> TestResult {
    run(false).await
}

#[ignore = "requires HARW_TEST_LIVE_INTERNAL_ONION=1 and three disposable Tor publishers"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn supervised_internal_cutover_preserves_one_client_job_and_cursor() -> TestResult {
    run(true).await
}

async fn run(supervised: bool) -> TestResult {
    if std::env::var("HARW_TEST_LIVE_INTERNAL_ONION").as_deref() != Ok("1") {
        return Err("live Internal Onion fixture was not explicitly enabled".into());
    }
    let (root, client, client_spec, deployment, trial, internal_spec) =
        tokio::task::spawn_blocking(move || -> TestResult<_> {
            let root = private_root()?;
            let path = root.path().canonicalize()?;
            let (client, spec) = client::Client::provision(&path)?;
            let deployment = fixture::Deployment::configure(&path, &client.gateway, supervised)?;
            let (trial, internal) = deployment.controller()?;
            Ok((root, client, spec, deployment, trial, internal))
        })
        .await??;
    let manager = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: 64,
            streams: 64,
        },
        [client_spec.clone(), internal_spec.clone()],
    )?;
    let (release, gate) = InitialOnionDispatch::closed();
    let _admission = client.listener.activate_accepted()?;
    let chat = manager.start(&client_spec.id, |_| {}, {
        let intake = client.listener.intake();
        let gate = gate.clone();
        move |stream| {
            let open = gate.is_open();
            let intake = intake.clone();
            async move {
                if open {
                    let _ = intake.serve_onion(stream, Duration::from_secs(8)).await;
                }
            }
        }
    })?;
    let internal = match trial.launch(
        manager.clone(),
        internal_spec,
        deployment.intake.clone(),
        (),
        gate,
    ) {
        Ok(run) => run,
        Err(error) => {
            chat.stop_and_join().await;
            return Err(error.into());
        }
    };
    let outcome: TestResult = async {
        wait_for_initial_onion_pair(
            Some(release),
            chat.status(),
            internal.initial_status(),
            Instant::now() + PUBLICATION_BUDGET,
        )
        .await?;
        let primary = primary_publication(&internal)?;
        let published = chat
            .wait_published(RPC)
            .await
            .ok_or("Client publication missing")?;
        assert_eq!(published.plane(), OnionPlane::Client);
        assert!(primary.service_id() == &deployment.genesis.id);
        assert_eq!(primary.locator_generation().get(), 1);
        let dial = OnionClient::launch(&OnionClientConfig::new(
            root.path().join("dial/state"),
            root.path().join("dial/cache"),
        ))?;
        if let Some(operator) = &deployment.operator {
            operator.prepare()?;
        }
        let pending = deployment.offer().await?;
        if let Some(operator) = &deployment.operator {
            operator.request_commit()?;
        }
        let transition = recipient::cutover(&deployment, &dial, &primary, &manager, pending);
        let ack = timeout_at(
            Instant::now() + Duration::from_secs(900),
            client.observe(&dial, &published, transition),
        )
        .await??;
        assert!(published.is_live() && !primary.is_live());
        deployment.confirmed(&ack).await?;
        if let Some(operator) = &deployment.operator {
            operator.retired()?;
        }
        Ok(())
    }
    .await;
    timeout(Duration::from_secs(90), async {
        tokio::join!(internal.stop_and_join(), chat.stop_and_join());
    })
    .await?;
    outcome?;
    if let Some(operator) = &deployment.operator {
        assert_eq!(operator.status()?["operator_online"], false);
    }
    // Reopen against the same independently provisioned pins after the
    // supervisor released its single-writer lease. Only generation two can boot.
    tokio::task::spawn_blocking(move || deployment.verify_reopen()).await??;
    Ok(())
}
