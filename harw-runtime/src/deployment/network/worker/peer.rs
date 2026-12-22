//! AgentPeer exposes one independently enrolled Internal readiness inlet.
//! A worker grant cannot act as a grant for parent control or remote tools.
use std::{sync::Arc, time::Duration};

use harw_node_listener::internal_probe::InternalProbeIntake;
use harw_onion::{
    OnionAggregateLimits, OnionPlane, OnionServer, OnionServerConfig, OnionServiceManager,
    OnionServiceSpec, OnionSupervisor,
};

use super::{BOOT, Lease, Owner};

pub(super) async fn start(owner: &Owner, lease: &Arc<Lease>) -> Option<OnionSupervisor> {
    let peer = owner.settings.peer.as_ref()?;
    let (service, version) = peer.publication.version()?;
    let (remote_service, remote) = owner.settings.outbound.version()?;
    // The address in use can be newer than the deployed one. Neither may be
    // the address of this inlet.
    if service == remote_service
        || version.locator() == remote.locator()
        || version.locator() == owner.destination.locator()
        || !lease.confirmed()
    {
        return None;
    }
    let identity = owner
        .credentials
        .hub
        .identity(&peer.identity, peer.key)
        .await?;
    let weak = Arc::downgrade(lease);
    // This profile has no Client listener. Exclude the actual outbound
    // identity from both sides of the independent inlet instead.
    let intake = InternalProbeIntake::new(
        service.clone(),
        version.clone(),
        identity,
        owner.credentials.hub.clone(),
        &owner.local.identity,
        [(
            owner.settings.recipient.node.clone(),
            owner.credentials.owner_transport.clone(),
        )],
        move |_, _| weak.upgrade().is_some_and(|lease| lease.ready()),
    )
    .ok()?;
    let mut config =
        OnionServerConfig::new(peer.directory.join("state"), peer.directory.join("cache"));
    config.nickname = "harw-agent-internal".into();
    config.virtual_port = version.locator().port();
    config.expected_locator = Some(version.locator().clone());
    config.limits.max_circuits = 4;
    config.limits.max_streams = 4;
    config.limits.max_streams_per_circuit = 2;
    config.bootstrap_timeout = BOOT;
    if &OnionServer::stored_identity(&config).ok()?? != version.locator() || !lease.confirmed() {
        return None;
    }
    let manager = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: 4,
            streams: 4,
        },
        [OnionServiceSpec {
            id: service.clone(),
            plane: OnionPlane::Internal,
            locator_generation: version.generation(),
            config,
        }],
    )
    .ok()?;
    let publisher = manager
        .start(
            &service,
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, Duration::from_secs(8)).await;
                }
            },
        )
        .ok()?;
    let publication = tokio::select! {
        biased;
        () = lease.stop.cancelled() => return None,
        result = publisher.wait_published(BOOT) => result?,
    };
    if !publication.is_live() || !lease.confirmed() {
        return None;
    }
    lease.publication.set(publication).ok()?;
    lease.ready().then_some(publisher)
}
