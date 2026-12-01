//! The normal independently authenticated client submits to the worker.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_cloud_gateway::fleet::wire::{
    HOSTED_TURN_PLACEMENT_PATH, HOSTED_TURN_RESERVE_PATH, HostedTurnPlacementRequest,
    HostedTurnReserveRequest,
};
use harw_cloud_gateway::fleet::{FleetDialer, HostedTurnReservation, PeerBinding};
use harw_node_transport::{
    ClientOptions, NodeIdentity, PinnedPeers, TranscriptWrappedVerifier, node_key_fingerprint,
};
use harw_onion::{OnionClient, OnionClientConfig, OnionLocator};
use harw_protocol::fleet_turn::{FleetTurnReceiptRef, FleetTurnRequest, FleetTurnRoute};
use harw_protocol::{Cursor, SessionPort};
use harw_session_remote::{ConnectOptions, ConnectionProfile, RemotePort, connect_node_onion_over};

pub(super) struct Request {
    pub hub_profile: PathBuf,
    pub worker_profile: PathBuf,
    pub worker_control: String,
    pub session: String,
    pub id: String,
    pub generation: u32,
    pub head: u64,
    pub input: PathBuf,
}

pub(super) fn run(home: Option<PathBuf>, request: Request) -> Result<(), String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet client runtime unavailable")?
        .block_on(submit(home, request))
}

pub(super) fn read_text(path: &Path, max: usize) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= max as u64)
    {
        return Err("expected a bounded regular input file".into());
    }
    let mut text = String::new();
    file.take(max as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    if text.len() > max {
        return Err("input exceeds the allowed size".into());
    }
    Ok(text)
}

pub(super) fn binding(profile: &ConnectionProfile, onion: &OnionLocator) -> Result<PeerBinding, String> {
    Ok(PeerBinding {
        node: profile.node_id().as_str().into(),
        fingerprint: node_key_fingerprint(profile.public_key()).ok_or("invalid node pin")?,
        onion: onion.to_string(),
    })
}

async fn submit(home: Option<PathBuf>, request: Request) -> Result<(), String> {
    let parse_profile = |path: &Path| {
        ConnectionProfile::from_json(&read_text(path, 16 * 1024)?)
            .map_err(|error| error.to_string())
    };
    let hub_profile = parse_profile(&request.hub_profile)?;
    let worker_profile = parse_profile(&request.worker_profile)?;
    let hub_onion = hub_profile
        .onion()
        .ok_or("hub profile has no Onion route")?;
    let worker_onion = worker_profile
        .onion()
        .ok_or("worker profile has no Onion session route")?;
    let control: OnionLocator = request
        .worker_control
        .parse()
        .map_err(|_| "invalid worker control Onion locator")?;
    if control.to_string() != request.worker_control
        || hub_onion.host() == worker_onion.host()
        || hub_onion.host() == control.host()
        || worker_onion.host() == control.host()
        || hub_profile.node_id() == worker_profile.node_id()
        || hub_profile.public_key() == worker_profile.public_key()
    {
        return Err(
            "hub, worker control and worker session must bind their independent trusted routes"
                .into(),
        );
    }
    let text = read_text(&request.input, harw_protocol::fleet_turn::MAX_TEXT_BYTES)?;
    let home = crate::home::resolve_home(home)?;
    let profile = harw_home::active_profile_name(&home);
    let state_dir = crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
    let local = crate::attach_cmd::load_node_identity(&home, &profile).await?;
    let local_pin =
        node_key_fingerprint(&local.identity.public_key).ok_or("invalid caller node pin")?;
    let pin_file = state_dir.join(crate::session_listener::PEERS_FILE);
    let check_pins = || -> Result<(), String> {
        let (_, keys) = super::read_exact_peers(&pin_file, local.node_id(), local_pin)?;
        if crate::session_serve_remote::remote_state_dir(&home)? != state_dir
            || keys.get(hub_profile.node_id().as_str()).map(Vec::as_slice)
                != Some(hub_profile.public_key())
            || keys
                .get(worker_profile.node_id().as_str())
                .map(Vec::as_slice)
                != Some(worker_profile.public_key())
        {
            return Err(
                "the active caller profile does not currently pin the selected hub and worker keys"
                    .into(),
            );
        }
        Ok(())
    };
    check_pins()?;
    let root = state_dir.join("attach-tor-client");
    let tor_state = root.join("state");
    let tor_cache = root.join("cache");
    for path in [&root, &tor_state, &tor_cache] {
        crate::session_serve::private_dir(path)?;
    }
    let tor = Arc::new(
        OnionClient::launch(&OnionClientConfig::new(tor_state, tor_cache))
            .map_err(|_| "fleet Onion client unavailable")?,
    );
    let dialer = FleetDialer::new(local.clone(), tor.clone());
    let hub = binding(&hub_profile, hub_onion)?;
    let worker = binding(&worker_profile, &control)?;
    let hub_identity = NodeIdentity {
        node_id: hub_profile.node_id().clone(),
        public_key: hub_profile.public_key().to_vec(),
        key_ref: String::new(),
    };
    let route: FleetTurnRoute = dialer
        .call(
            &hub,
            &hub_identity,
            HOSTED_TURN_PLACEMENT_PATH,
            &HostedTurnPlacementRequest {
                worker: worker.clone(),
                session: request.session.clone(),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    if route.worker.node != worker.node
        || route.worker.fingerprint != worker.fingerprint
        || route.worker.onion != worker.onion
        || route.onion != worker_onion.to_string()
        || route.session.as_str() != request.session
    {
        return Err("the hub's placement differs from the selected exact worker or session".into());
    }
    let submission = FleetTurnRequest {
        route,
        id: request.id,
        text,
        expect_head: Cursor {
            generation: request.generation,
            durable: request.head,
            live: 0,
        },
    };
    let digest = submission
        .payload_digest()
        .ok_or("invalid fleet hosted-turn input")?;
    check_pins()?;
    let io = tor
        .dial(worker_onion, Duration::from_secs(60))
        .await
        .map_err(|_| "the pinned worker session Onion route is unavailable")?;
    let mut peers = PinnedPeers::new();
    peers
        .pin(
            worker_profile.node_id().clone(),
            worker_profile.public_key().to_vec(),
        )
        .map_err(|_| "invalid worker session key pin")?;
    let verifier = TranscriptWrappedVerifier::new(peers);
    let mut options = ConnectOptions::new("fleet hosted turn");
    options
        .features
        .push(harw_protocol::fleet_turn::FEATURE.into());
    let connection = connect_node_onion_over(
        io,
        worker_profile.node_id(),
        &local,
        &verifier,
        options,
        &ClientOptions::default(),
    )
    .await
    .map_err(|error| error.to_string())?;
    check_pins()?;
    let reserved: HostedTurnReservation = dialer
        .call(
            &hub,
            &hub_identity,
            HOSTED_TURN_RESERVE_PATH,
            &HostedTurnReserveRequest {
                route: submission.route.clone(),
                id: submission.id.clone(),
                digest,
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    if reserved.route != submission.route
        || reserved.control.id != submission.id
        || reserved.control.digest != digest
        || reserved.control.hub.endpoint != hub
        || reserved.control.actor.node != local.node_id().as_str()
        || reserved.control.actor.fingerprint != local_pin
    {
        return Err(
            "the fleet reservation did not bind the exact originating client and input".into(),
        );
    }
    check_pins()?;
    let prior = submission
        .receipt_ref()
        .ok_or("invalid receipt reference")?;
    eprintln!(
        "Fleet receipt {}",
        serde_json::to_string(&prior).map_err(|error| error.to_string())?
    );
    let receipt = RemotePort::new(connection)
        .submit_fleet_turn(submission)
        .await
        .map_err(|error| format!("fleet turn request failed for the same operation ID: {error}"))?;
    println!(
        "{}",
        serde_json::to_string(&receipt).map_err(|error| error.to_string())?
    );
    Ok(())
}

pub(super) fn status(home: Option<PathBuf>, worker: &Path, receipt: &Path) -> Result<(), String> {
    let worker = ConnectionProfile::from_json(&read_text(worker, 16 * 1024)?)
        .map_err(|error| error.to_string())?;
    let prior: FleetTurnReceiptRef =
        serde_json::from_slice(read_text(receipt, 8 * 1024)?.as_bytes())
            .map_err(|error| error.to_string())?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet receipt runtime unavailable")?
        .block_on(async {
            let onion = worker
                .onion()
                .ok_or("the Worker profile does not have an Onion route")?;
            if prior.worker.node != worker.node_id().as_str()
                || node_key_fingerprint(worker.public_key()) != Some(prior.worker.fingerprint)
            {
                return Err("the receipt belongs to a different Worker key".into());
            }
            let home = crate::home::resolve_home(home)?;
            let name = harw_home::active_profile_name(&home);
            let remote = crate::session_serve_remote::remote_state_dir_for_profile(&home, &name)?;
            let local = crate::attach_cmd::load_node_identity(&home, &name).await?;
            let local_pin = node_key_fingerprint(&local.identity.public_key)
                .ok_or("invalid caller node pin")?;
            let pins = remote.join(crate::session_listener::PEERS_FILE);
            let current = || -> Result<(), String> {
                let (_, keys) = super::read_exact_peers(&pins, local.node_id(), local_pin)?;
                if crate::session_serve_remote::remote_state_dir(&home)? != remote
                    || keys.get(worker.node_id().as_str()).map(Vec::as_slice)
                        != Some(worker.public_key())
                {
                    return Err("the caller profile no longer pins the selected Worker".into());
                }
                Ok(())
            };
            current()?;
            let root = remote.join("attach-tor-client");
            let state = root.join("state");
            let cache = root.join("cache");
            for path in [&root, &state, &cache] {
                crate::session_serve::private_dir(path)?;
            }
            let tor = OnionClient::launch(&OnionClientConfig::new(state, cache))
                .map_err(|_| "fleet Onion client unavailable")?;
            let io = tor
                .dial(onion, Duration::from_secs(60))
                .await
                .map_err(|_| "the pinned Worker Onion route is unavailable")?;
            let mut peers = PinnedPeers::new();
            peers
                .pin(worker.node_id().clone(), worker.public_key().to_vec())
                .map_err(|_| "invalid Worker key pin")?;
            let mut options = ConnectOptions::new("fleet turn receipt");
            options
                .features
                .push(harw_protocol::fleet_turn::FEATURE.into());
            let connection = connect_node_onion_over(
                io,
                worker.node_id(),
                &local,
                &TranscriptWrappedVerifier::new(peers),
                options,
                &ClientOptions::default(),
            )
            .await
            .map_err(|error| error.to_string())?;
            current()?;
            let status = RemotePort::new(connection)
                .fleet_turn_receipt(prior)
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "{}",
                serde_json::to_string(&status).map_err(|error| error.to_string())?
            );
            Ok(())
        })
}
