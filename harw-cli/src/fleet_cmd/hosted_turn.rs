//! Text dispatch and receipt lookup on the original authenticated Worker.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_node_transport::node_key_fingerprint;
use harwness_sdk::{
    ConnectionProfile, NodeContext, SessionId,
    fleet::{
        FleetOperationId, FleetTranscriptHead, FleetTurnOutcome, FleetTurnReceipt,
        FleetWorkerProfile, MAX_HOSTED_TURN_TEXT_BYTES,
    },
};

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

pub(super) fn read_profile(path: &Path) -> Result<ConnectionProfile, String> {
    ConnectionProfile::from_json(&read_text(path, 16 * 1024)?).map_err(|error| error.to_string())
}

type CurrentTrust = Arc<dyn Fn(&ConnectionProfile) -> bool + Send + Sync>;

pub(super) async fn sdk_context(
    home: Option<PathBuf>,
    peers: &[ConnectionProfile],
) -> Result<(NodeContext, CurrentTrust), String> {
    let home = crate::home::resolve_home(home)?;
    let name = harw_home::active_profile_name(&home);
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(&home, &name)?;
    let local = crate::attach_cmd::load_node_identity(&home, &name).await?;
    let pin = node_key_fingerprint(&local.identity.public_key).ok_or("invalid caller node pin")?;
    let root = remote.join("attach-tor-client");
    let state = root.join("state");
    let cache = root.join("cache");
    let pins = remote.join(crate::session_listener::PEERS_FILE);
    let node = local.node_id().clone();
    let current: CurrentTrust = Arc::new(move |profile| {
        let Ok((_, keys)) = super::read_exact_peers(&pins, &node, pin) else {
            return false;
        };
        crate::session_serve_remote::remote_state_dir(&home).is_ok_and(|dir| dir == remote)
            && keys.get(profile.node_id()).map(Vec::as_slice) == Some(profile.public_key())
    });
    if peers.iter().any(|peer| !current(peer)) {
        return Err(
            "the active caller profile does not currently pin the selected fleet nodes".into(),
        );
    }
    for path in [&root, &state, &cache] {
        crate::session_serve::private_dir(path)?;
    }
    let context = NodeContext::from_transport_node(local, peers)
        .map_err(|error| error.to_string())?
        .with_onion_storage(state, cache);
    Ok((context, current))
}

async fn submit(home: Option<PathBuf>, request: Request) -> Result<(), String> {
    let hub = read_profile(&request.hub_profile)?;
    let service = read_profile(&request.worker_profile)?;
    let text = read_text(&request.input, MAX_HOSTED_TURN_TEXT_BYTES)?;
    let id = FleetOperationId::new(request.id).map_err(|error| error.to_string())?;
    let session = SessionId::new(request.session).map_err(|error| error.to_string())?;
    let (context, current) = sdk_context(home, &[hub.clone(), service.clone()]).await?;
    let profile = FleetWorkerProfile::new(service, &request.worker_control)
        .map_err(|error| error.to_string())?;
    let fleet = context
        .fleet(&hub, None)
        .map_err(|error| error.to_string())?
        .with_current_trust(move |peer| current(peer));
    let snapshot = fleet.snapshot().await.map_err(|error| error.to_string())?;
    let worker = fleet
        .select_worker(&snapshot, &profile)
        .map_err(|error| error.to_string())?;
    let placement = fleet
        .resolve_hosted_turn(&worker, &session)
        .await
        .map_err(|error| error.to_string())?;
    let head = FleetTranscriptHead {
        generation: request.generation,
        durable: request.head,
    };
    let mut turn = fleet
        .prepare_hosted_turn(&placement, id, text, head)
        .map_err(|error| error.to_string())?;
    eprintln!(
        "Fleet receipt {}",
        turn.receipt().token().map_err(|error| error.to_string())?
    );
    let outcome = fleet
        .submit_hosted_turn(&mut turn)
        .await
        .map_err(|error| error.to_string())?;
    print_outcome(outcome)
}

pub(super) fn status(home: Option<PathBuf>, worker: &Path, receipt: &Path) -> Result<(), String> {
    let worker = read_profile(worker)?;
    let receipt = FleetTurnReceipt::parse(&read_text(receipt, 8 * 1024)?)
        .map_err(|error| error.to_string())?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet receipt runtime unavailable")?
        .block_on(async {
            let (context, current) = sdk_context(home, std::slice::from_ref(&worker)).await?;
            let result = context
                .fleet_receipts()
                .with_current_trust(move |peer| current(peer))
                .hosted_turn(&worker, &receipt)
                .await
                .map_err(|error| error.to_string())?;
            print_outcome(result)
        })
}

fn print_outcome(outcome: FleetTurnOutcome) -> Result<(), String> {
    let output = match outcome {
        FleetTurnOutcome::Accepted { position } => {
            serde_json::json!({"recorded":{"result":"accepted","position":position}})
        }
        FleetTurnOutcome::Stale { head } => {
            serde_json::json!({"recorded":{"result":"stale","head":{"generation":head.generation,"durable":head.durable,"live":0}}})
        }
        FleetTurnOutcome::QueueFull => serde_json::json!({"recorded":{"result":"queue_full"}}),
        FleetTurnOutcome::Denied => {
            serde_json::json!({"recorded":{"result":"denied","reason":"session admission denied"}})
        }
        FleetTurnOutcome::OutcomeUnknown => serde_json::json!("outcome_unknown"),
        _ => return Err("unknown hosted-turn outcome; query the original receipt".into()),
    };
    println!("{output}");
    Ok(())
}
