//! Explicit operator-only composition for the isolated read-only status route.

use std::fs::{File, Metadata};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_config::infrastructure_toml::InfrastructureSection;
use harw_fsutil::{OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow};
use harw_infra_client::KeyRef;
use harw_node_listener::{StreamIntake, internal_probe::InternalProbeIntake};
use harw_node_transport::{AuthHubNodeSigner, NodeIdentity};
use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
use harw_onion::{
    AcceptLimits, IsolatedOnionPair, IsolatedOnionPlan, IsolatedOnionSpec, OnionLocator,
    OnionServerConfig, OnionServiceId, PublisherBudget,
};
use harw_types::NodeId;
use serde::Deserialize;

use super::{HubSign, ONION_HANDSHAKE_TIMEOUT, ONION_LOCATOR};

const MAX_CONFIG: u64 = 320 * 1024;
const MAX_PEERS: usize = 64;
const CLIENT_LIMIT: usize = 40;
const INTERNAL_LIMIT: usize = 24;
const PAIR_LIMIT: usize = 64;
const INTERNAL_NICKNAME: &str = "harw-agent-internal";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    service_id: String,
    node: NodeId,
    directory: PathBuf,
    locator: String,
    locator_generation: u64,
    peers: Vec<Peer>,
    #[serde(default)]
    capacity: Capacity,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Capacity {
    client: Option<LaneCapacity>,
    internal: Option<LaneCapacity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneCapacity {
    circuits: usize,
    streams: usize,
    streams_per_circuit: u32,
}

impl Capacity {
    fn resolve(self) -> Result<(AcceptLimits, AcceptLimits), String> {
        let client = LaneCapacity::resolve(self.client, CLIENT_LIMIT)?;
        let internal = LaneCapacity::resolve(self.internal, INTERNAL_LIMIT)?;
        // Each value is already bounded, so neither sum can overflow.
        if client.max_circuits + internal.max_circuits > PAIR_LIMIT
            || client.max_streams + internal.max_streams > PAIR_LIMIT
        {
            return Err("isolated Onion pair exceeds the shared capacity ceiling".into());
        }
        Ok((client, internal))
    }
}

impl LaneCapacity {
    fn resolve(value: Option<Self>, default_capacity: usize) -> Result<AcceptLimits, String> {
        let defaults = AcceptLimits::default();
        let value = value.unwrap_or(Self {
            circuits: default_capacity,
            streams: default_capacity,
            streams_per_circuit: defaults.max_streams_per_circuit,
        });
        if !(1..=PAIR_LIMIT).contains(&value.circuits)
            || !(1..=PAIR_LIMIT).contains(&value.streams)
            || !usize::try_from(value.streams_per_circuit)
                .is_ok_and(|per_circuit| (1..=value.streams).contains(&per_circuit))
        {
            return Err("invalid isolated Onion lane capacity".into());
        }
        Ok(AcceptLimits {
            max_circuits: value.circuits,
            max_streams: value.streams,
            max_streams_per_circuit: value.streams_per_circuit,
            ..defaults
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    node: NodeId,
    public_key_hex: String,
}

struct ConfigPin {
    path: PathBuf,
    file: File,
}

impl ConfigPin {
    fn open(path: &Path) -> Result<Self, String> {
        let file = open_config(path)?;
        Ok(Self { path: path.to_owned(), file })
    }

    fn current(&self) -> bool {
        let Ok(current) = open_config(&self.path).and_then(|file| file.metadata()
            .map_err(|_| "internal probe settings unavailable".to_owned()))
        else { return false; };
        let Ok(pinned) = self.file.metadata() else { return false; };
        // Compare both the file identity and the time/size observed at
        // startup; a changed file revokes admission until restart.
        file_revision(&current) == file_revision(&pinned)
    }
}

fn file_revision(m: &Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}

fn open_config(path: &Path) -> Result<File, String> {
    let relative = path.strip_prefix("/").map_err(|_| "internal probe config must be absolute")?;
    let root = open_dir_nofollow(Path::new("/")).map_err(|_| "internal probe settings unavailable")?;
    let file = open_beneath(&root, relative, OpenMode::read_only())
        .map_err(|_| "internal probe settings unavailable")?;
    ensure_private_regular(&file).map_err(|_| "internal probe config must be owner-only")?;
    let meta = file.metadata().map_err(|_| "internal probe settings unavailable")?;
    if meta.nlink() != 1 || meta.len() > MAX_CONFIG {
        return Err("internal probe config shape refused".into());
    }
    Ok(file)
}

fn owned_directory(path: &Path) -> Result<(), String> {
    let relative = path.strip_prefix("/").map_err(|_| "internal probe directory must be absolute")?;
    let root = open_dir_nofollow(Path::new("/")).map_err(|_| "internal probe directory unavailable")?;
    let dir = open_beneath(&root, relative, OpenMode::read_only())
        .map_err(|_| "internal probe directory unavailable")?;
    ensure_owned_directory(&dir).map_err(|_| "internal probe directory owner refused")?;
    let meta = dir.metadata().map_err(|_| "internal probe directory unavailable")?;
    if meta.mode() & 0o077 != 0 {
        return Err("internal probe directory must be private".into());
    }
    Ok(())
}

pub(super) struct Prepared {
    spec: IsolatedOnionSpec,
    intake: InternalProbeIntake,
    client_limits: AcceptLimits,
}

pub(super) async fn prepare(
    path: &Path,
    infrastructure: &InfrastructureSection,
    client: &NodeIdentity,
) -> Result<Prepared, String> {
    let pin = ConfigPin::open(path)?;
    let revision = pin.file.metadata().map_err(|_| "internal probe config unavailable")?;
    let mut raw = Vec::new();
    (&pin.file).take(MAX_CONFIG + 1).read_to_end(&mut raw)
        .map_err(|_| "internal probe config unavailable")?;
    let pinned_revision = file_revision(&revision);
    if raw.len() as u64 > MAX_CONFIG
        || !pin.current()
        || pin.file.metadata().map(|m| file_revision(&m)).ok() != Some(pinned_revision)
    {
        return Err("internal probe config changed while reading".into());
    }
    let settings: Settings = toml::from_str(std::str::from_utf8(&raw)
        .map_err(|_| "invalid internal probe config")?)
        .map_err(|_| "invalid internal probe config")?;
    if settings.peers.is_empty() || settings.peers.len() > MAX_PEERS {
        return Err("internal probe peer list out of bounds".into());
    }
    let (client_limits, internal_limits) = settings.capacity.resolve()?;
    let service = OnionServiceId::new(settings.service_id).map_err(|e| e.to_string())?;
    let generation = LocatorGeneration::new(settings.locator_generation).map_err(|e| e.to_string())?;
    let locator = settings.locator.parse::<OnionLocator>().map_err(|_| "invalid internal locator pin")?;
    let state = settings.directory.join("state");
    let cache = settings.directory.join("cache");
    for dir in [&settings.directory, &state, &cache] {
        owned_directory(dir)?;
    }
    let mut publisher = OnionServerConfig::new(state, cache);
    publisher.nickname = INTERNAL_NICKNAME.into();
    publisher.virtual_port = locator.port();
    publisher.expected_locator = Some(locator.clone());
    publisher.limits = internal_limits;
    let pins = settings.peers.into_iter().map(|peer| {
        if peer.public_key_hex.len() != 2 * harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN {
            return Err("invalid internal pinned peer key");
        }
        let key = hex::decode(peer.public_key_hex).map_err(|_| "invalid internal pinned peer key")?;
        Ok((peer.node, key))
    }).collect::<Result<Vec<_>, _>>()?;
    let hub = crate::secret_store::authhub_client(infrastructure)?;
    let ns = AuthHubNodeSigner::service_key_namespace();
    let key = KeyRef::latest(ns, settings.node.as_str()).map_err(|_| "invalid internal key reference")?;
    let public_key = hub.public_key(&key).await.map_err(|_| "internal service key unavailable")?.into_vec();
    let identity = NodeIdentity {
        key_ref: format!("{ns}/{}", settings.node.as_str()),
        node_id: settings.node,
        public_key,
    };
    let intake = InternalProbeIntake::new(
        service.clone(), LocatorVersion::new(generation, locator), identity,
        Arc::new(HubSign(hub)), client, pins,
        move |_, _| {
            pin.current() && pin.file.metadata().map(|m| file_revision(&m)).ok() == Some(pinned_revision)
        },
    ).map_err(|e| e.to_string())?;
    Ok(Prepared {
        spec: IsolatedOnionSpec { id: service, locator_generation: generation, publisher },
        intake,
        client_limits,
    })
}

pub(super) async fn launch_pair(
    dir: &Path,
    intake: StreamIntake,
    probe: Prepared,
) -> Result<IsolatedOnionPair, String> {
    // The existing client must already have an independently pinned identity.
    // Opting in cannot provision a replacement or silently fall back.
    let locator = crate::onion_identity::expected_locator(dir)?
        .ok_or("internal probe requires an existing pinned client Onion locator")?;
    let state = dir.join("state");
    let cache = dir.join("cache");
    for dir in [dir, state.as_path(), cache.as_path()] {
        owned_directory(dir)?;
    }
    let mut client = OnionServerConfig::new(state, cache);
    client.virtual_port = locator.port();
    client.expected_locator = Some(locator.clone());
    client.limits = probe.client_limits;
    let client = IsolatedOnionSpec {
        id: OnionServiceId::new("harw-session").map_err(|e| e.to_string())?,
        locator_generation: LocatorGeneration::FIRST,
        publisher: client,
    };
    let pair = IsolatedOnionPlan::prepare(client, probe.spec, PublisherBudget { circuits: PAIR_LIMIT, streams: PAIR_LIMIT })
        .map_err(|e| e.to_string())?;
    let pair = pair.launch(
        |_| {},
        move |stream| {
            let intake = intake.clone();
            async move { let _ = intake.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await; }
        },
        move |stream| {
            let probe = probe.intake.clone();
            async move { let _ = probe.serve_onion(stream, ONION_HANDSHAKE_TIMEOUT).await; }
        },
    ).await.map_err(|_| "isolated Onion pair did not start".to_owned())?;
    let _ = ONION_LOCATOR.set(locator.to_string());
    Ok(pair)
}
