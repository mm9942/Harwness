//! An exact C1 operation, coordinated by the hub and executed by its worker.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_cloud_gateway::fleet::wire::{
    CoordinatorStatus, FleetStatus, PROCESS_RESERVE_PATH, STATUS_PATH,
};
use harw_cloud_gateway::fleet::{FleetDialer, PeerBinding, ProcessReservation};
use harw_node_transport::{
    ClientOptions, LocalNode, NodeIdentity, PinnedPeers, TranscriptWrappedVerifier,
    node_key_fingerprint,
};
use harw_onion::{OnionClient, OnionClientConfig, OnionLocator};
use harw_session_remote::operator_command::{CommandStatus, Connection, Event, Receipt};
use harw_session_remote::{ConnectCancellation, ConnectionProfile, connect_operator_command_over};
use harwness_sdk::OperatorCommandReceipt;

use super::hosted_turn::{binding, read_text};

pub(super) enum Action {
    Submit {
        hub_profile: PathBuf,
        worker_profile: PathBuf,
        worker_control: String,
        profile: String,
        id: String,
    },
    Status {
        worker_profile: PathBuf,
        receipt: String,
    },
}

pub(super) fn run(home: Option<PathBuf>, action: Action) -> Result<(), String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet process client runtime unavailable")?
        .block_on(async {
            let device = Device::open(home).await?;
            match action {
                Action::Submit {
                    hub_profile,
                    worker_profile,
                    worker_control,
                    profile,
                    id,
                } => {
                    device
                        .submit(
                            read_profile(&hub_profile)?,
                            read_profile(&worker_profile)?,
                            &worker_control,
                            &profile,
                            id,
                        )
                        .await
                }
                Action::Status {
                    worker_profile,
                    receipt,
                } => {
                    let worker = read_profile(&worker_profile)?;
                    device.check_pin(&worker)?;
                    let worker_pin = node_key_fingerprint(worker.public_key())
                        .ok_or("invalid Worker key pin")?;
                    let wire = OperatorCommandReceipt::parse(&receipt)
                        .and_then(|saved| {
                            saved.wire_token_for_source(
                                worker.node_id().as_str(),
                                worker_pin,
                                device.local.node_id().as_str(),
                                device.pin,
                            )
                        })
                        .map_err(|error| error.to_string())?;
                    let receipt =
                        Receipt::parse(&wire).map_err(|_| "invalid original C1 receipt")?;
                    let mut connection = device.connect(&worker).await?;
                    device.check_pin(&worker)?;
                    print_status(
                        connection
                            .status(&receipt)
                            .await
                            .map_err(|error| error.to_string())?,
                    )
                }
            }
        })
}

fn read_profile(path: &Path) -> Result<ConnectionProfile, String> {
    ConnectionProfile::from_json(&read_text(path, 16 * 1024)?).map_err(|error| error.to_string())
}

struct Device {
    home: PathBuf,
    remote: PathBuf,
    local: LocalNode,
    pin: [u8; 32],
    tor: Arc<OnionClient>,
}

impl Device {
    async fn open(home: Option<PathBuf>) -> Result<Self, String> {
        let home = crate::home::resolve_home(home)?;
        let profile = harw_home::active_profile_name(&home);
        let remote = crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
        let local = crate::attach_cmd::load_node_identity(&home, &profile).await?;
        let pin =
            node_key_fingerprint(&local.identity.public_key).ok_or("invalid caller node pin")?;
        let root = remote.join("attach-tor-client");
        let state = root.join("state");
        let cache = root.join("cache");
        for path in [&root, &state, &cache] {
            crate::session_serve::private_dir(path)?;
        }
        let tor = Arc::new(
            OnionClient::launch(&OnionClientConfig::new(state, cache))
                .map_err(|_| "fleet Onion client unavailable")?,
        );
        Ok(Self {
            home,
            remote,
            local,
            pin,
            tor,
        })
    }

    fn check_pin(&self, profile: &ConnectionProfile) -> Result<(), String> {
        let pins = self.remote.join(crate::session_listener::PEERS_FILE);
        let (_, keys) = super::read_exact_peers(&pins, self.local.node_id(), self.pin)?;
        if crate::session_serve_remote::remote_state_dir(&self.home)? != self.remote
            || keys.get(profile.node_id().as_str()).map(Vec::as_slice) != Some(profile.public_key())
        {
            return Err("the active caller profile no longer pins the selected fleet node".into());
        }
        Ok(())
    }

    async fn connect(&self, profile: &ConnectionProfile) -> Result<Connection, String> {
        let onion = profile
            .onion()
            .ok_or("the Worker profile needs its C1 Onion route")?;
        let stream = self
            .tor
            .dial_operator_command_retaining_client(
                onion,
                Duration::from_secs(60),
                Duration::from_secs(15),
            )
            .await
            .map_err(|_| "the pinned Worker command Onion route is unavailable")?;
        let mut peers = PinnedPeers::new();
        peers
            .pin(profile.node_id().clone(), profile.public_key().to_vec())
            .map_err(|_| "invalid Worker C1 key pin")?;
        connect_operator_command_over(
            stream,
            profile,
            &self.local,
            &TranscriptWrappedVerifier::new(peers),
            &ClientOptions::default(),
            &ConnectCancellation::new(),
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn submit(
        &self,
        hub: ConnectionProfile,
        worker: ConnectionProfile,
        control: &str,
        profile: &str,
        id: String,
    ) -> Result<(), String> {
        self.check_pin(&hub)?;
        self.check_pin(&worker)?;
        let hub_onion = hub.onion().ok_or("the Hub profile needs its Onion route")?;
        let worker_onion = worker
            .onion()
            .ok_or("the Worker profile needs its C1 Onion route")?;
        let worker_control: OnionLocator = control
            .parse()
            .map_err(|_| "invalid Worker control Onion locator")?;
        if worker_control.to_string() != control
            || hub.node_id() == worker.node_id()
            || hub.public_key() == worker.public_key()
            || hub_onion.host() == worker_onion.host()
            || hub_onion.host() == worker_control.host()
            || worker_onion.host() == worker_control.host()
        {
            return Err("Hub, C1 and Worker control require their exact independent routes".into());
        }
        let hub_binding = binding(&hub, hub_onion)?;
        let worker_binding = binding(&worker, &worker_control)?;
        let hub_identity = NodeIdentity {
            node_id: hub.node_id().clone(),
            public_key: hub.public_key().to_vec(),
            key_ref: String::new(),
        };
        let dialer = FleetDialer::new(self.local.clone(), self.tor.clone());

        // Establish Tor and authenticate the current Hub before issuing a
        // short-lived offer on the separate C1 channel.
        let initial: FleetStatus = dialer
            .call(&hub_binding, &hub_identity, STATUS_PATH, &())
            .await
            .map_err(|error| error.to_string())?;
        let CoordinatorStatus::Active(hub_generation) = initial.coordinator else {
            return Err("the selected Hub is not active".into());
        };
        if hub_generation.endpoint != hub_binding
            || !initial.workers.iter().any(|entry| {
                entry.membership.grant.endpoint == worker_binding
                    && entry.membership.revoked.is_none()
                    && entry.adopted_generation == Some(hub_generation.generation)
            })
        {
            return Err("the selected Worker has not adopted this Hub generation".into());
        }
        let mut connection = self.connect(&worker).await?;
        self.check_pin(&worker)?;
        let offer = connection
            .prepare_fleet_process(profile, id)
            .await
            .map_err(|error| error.to_string())?;
        let route = &offer.placement;
        if PeerBinding::from(&route.worker) != worker_binding
            || route.fleet != initial.fleet
            || route.owner_onion != worker_onion.to_string()
        {
            return Err("the C1 offer belongs to another fleet or Worker route".into());
        }
        self.check_pin(&hub)?;
        let reserved: ProcessReservation = dialer
            .call(&hub_binding, &hub_identity, PROCESS_RESERVE_PATH, &offer)
            .await
            .map_err(|error| error.to_string())?;
        if reserved.control.worker != worker_binding
            || reserved.control.worker_epoch != route.worker_epoch
            || reserved.control.hub.endpoint != hub_binding
            || reserved.control.hub.generation != hub_generation.generation
            || reserved.control.digest != route.digest().map_err(|_| "invalid process placement")?
            || reserved.control.id != route.receipt.request_id
            || reserved.control.actor.fingerprint != self.pin
            || reserved.control.actor.node != self.local.node_id().as_str()
        {
            return Err("the Hub reserved a different process or caller".into());
        }
        self.check_pin(&hub)?;
        self.check_pin(&worker)?;
        let scoped_receipt = OperatorCommandReceipt::bind_wire_token(
            &route.receipt.token(),
            worker.node_id().as_str(),
            worker_binding.fingerprint,
            self.local.node_id().as_str(),
            self.pin,
        )
        .map_err(|error| error.to_string())?;
        eprintln!("C1 receipt {}", scoped_receipt.token());
        let mut status = connection
            .commit_fleet_process(&offer)
            .await
            .map_err(|error| error.to_string())?;
        while connection.is_streaming() {
            match connection
                .next_event()
                .await
                .map_err(|error| error.to_string())?
            {
                Event::Output(output) => {
                    let text = harwness_sdk::operator_command_text(&output.bytes);
                    let result = match output.channel {
                        harw_session_remote::operator_command::Channel::Stdout => {
                            std::io::stdout().write_all(text.as_bytes())
                        }
                        harw_session_remote::operator_command::Channel::Stderr => {
                            std::io::stderr().write_all(text.as_bytes())
                        }
                    };
                    result.map_err(|error| error.to_string())?;
                }
                Event::Finished(final_status) => status = final_status,
                _ => return Err("unknown C1 frame; query the original receipt".into()),
            }
        }
        print_status(status)
    }
}

fn print_status(status: CommandStatus) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string(&status).map_err(|error| error.to_string())?
    );
    Ok(())
}
