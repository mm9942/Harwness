//! Native profiled entry. This state exists only in a signed executable
//! after explicit operator selection, never in the ordinary CLI.
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use harw_agent_artifact::TransportProfile;
#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
use harw_protocol::onion_rollover::RouteVersion;
use harw_runtime::deployment::network::{Deployment, Entry};
use harw_types::ContentDigest;

use super::{EmbeddedUia, HomeChoice};
use crate::{
    attach_cmd::{NodeRoute, Target},
    cli::Command,
};

const REFUSED: &str = "embedded transport selection, caller or route is unavailable";

struct Active {
    home: PathBuf,
    profile: String,
    deployment: Arc<Deployment>,
}

static ACTIVE: OnceLock<Active> = OnceLock::new();
#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
static GATEWAY: OnceLock<Arc<harw_runtime::EmbeddedAgent>> = OnceLock::new();

pub(super) fn run(
    embedded: EmbeddedUia,
    home: HomeChoice,
    profile: TransportProfile,
) -> Result<(), String> {
    if embedded
        .transport
        .is_none_or(|manifest| manifest.profile != profile)
    {
        return Err(REFUSED.into());
    }
    let mut deployment = Deployment::load(
        &embedded.artifact.digest(),
        &embedded.ir.id.to_string(),
        profile,
    )
    .map_err(|error| error.to_string())?;
    let (cli, _) = crate::parse_cli();
    if let HomeChoice::Named(name) = home {
        harw_home::set_named_home(name).map_err(|error| error.to_string())?;
    }
    crate::apply_process_globals(&cli.global)?;
    let home = crate::home::resolve_home(cli.global.home)?;
    let name = harw_home::active_profile_name(&home);
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(&home, &name)?;
    let (peers, internal) = match (deployment.entry(), &cli.command) {
        (Entry::Client { alias, peers, .. }, Some(Command::Attach(args)))
            if args.host.as_ref() == Some(alias)
                && args.socket.is_none()
                && rollover_admitted(
                    args.rollover_preflight
                        || args.rollover_recover.is_some()
                        || args.rollover_fetch,
                ) =>
        {
            (*peers, None)
        }
        #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
        (
            Entry::Gateway {
                peers,
                internal_settings,
                ..
            },
            Some(Command::Gateway {
                session_socket: None,
                telemetry,
                action: None,
            }),
        ) if telemetry.metrics_prometheus_port.is_none()
            && telemetry.metrics_otlp_endpoint.is_none() =>
        {
            (*peers, *internal_settings)
        }
        _ => return Err(REFUSED.into()),
    };
    deployment
        .retain(&remote.join(crate::session_listener::PEERS_FILE), peers)
        .map_err(|error| error.to_string())?;
    let pins = crate::session_serve_remote::read_private_peer_pins(&remote)?;
    if ContentDigest::of(pins.as_bytes()) != peers
        || crate::session_listener::parse_peers(&pins).0.is_empty()
    {
        return Err(REFUSED.into());
    }
    match (internal, std::env::var_os("HARW_INTERNAL_PROBE_CONFIG")) {
        (None, None) => {}
        (Some(expected), Some(path)) => deployment
            .retain(&PathBuf::from(path), expected)
            .map_err(|error| error.to_string())?,
        _ => return Err(REFUSED.into()),
    }
    let child_policy = match deployment.entry() {
        Entry::Gateway { child_policy, .. } => *child_policy,
        _ => None,
    };
    match (
        child_policy,
        std::env::var_os("HARW_EMBEDDED_REMOTE_CHILD_POLICY"),
    ) {
        (None, None) => {}
        #[cfg(feature = "eop-dual-plane")]
        (Some(expected), Some(path))
            if profile == TransportProfile::DualPlane
                && std::env::var_os("HARW_INTERNAL_ATTEMPT_DIRECTORY").is_some() =>
        {
            let path = PathBuf::from(path);
            deployment.retain(&path, expected).map_err(|_| REFUSED)?;
            crate::gateway::prepare_remote_child(path, expected, &remote)?;
        }
        _ => return Err(REFUSED.into()),
    }
    let deployment = Arc::new(deployment);
    ACTIVE
        .set(Active {
            home: home.clone(),
            profile: name,
            deployment: deployment.clone(),
        })
        .map_err(|_| REFUSED)?;
    if !current() {
        return Err(REFUSED.into());
    }
    match cli.command {
        Some(Command::Attach(args)) => crate::attach_cmd::run_embedded_client(&args, home),
        #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
        Some(Command::Gateway { .. }) => crate::gateway::run_embedded(home, deployment, embedded),
        _ => Err(REFUSED.into()),
    }
}

/// One explicit rollover visit of the deployed alias. Only a build with the
/// hosted attachment can follow a signed address change.
fn rollover_admitted(requested: bool) -> bool {
    !requested || cfg!(feature = "onion")
}

pub(crate) fn current() -> bool {
    ACTIVE.get().is_none_or(|active| {
        active.deployment.current()
            && harw_home::active_profile_name(&active.home) == active.profile
    })
}

pub(crate) async fn withdrawn() {
    while current() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub(crate) fn client_target(
    target: &Target,
    identity: &harw_node_transport::NodeIdentity,
    pins: &str,
) -> Result<(), String> {
    let Some(active) = ACTIVE.get() else {
        return Ok(());
    };
    let Entry::Client {
        alias,
        node,
        caller,
        key,
        locator,
        peers,
    } = active.deployment.entry()
    else {
        return Err(REFUSED.into());
    };
    if current()
        && caller != node
        && &identity.node_id == caller
        && harw_node_transport::node_key_fingerprint(&identity.public_key) == Some(*key.as_bytes())
        && ContentDigest::of(pins.as_bytes()) == *peers
        && matches!(target, Target::Node {
            alias: expected, endpoint, expected_node, route: NodeRoute::OnionOnly,
        } if expected == alias && expected_node == node.as_str() && endpoint == locator)
    {
        return Ok(());
    }
    Err(REFUSED.into())
}

#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
pub(crate) fn gateway_profile() -> Option<TransportProfile> {
    let active = ACTIVE.get()?;
    matches!(active.deployment.entry(), Entry::Gateway { .. }).then(|| active.deployment.profile())
}

/// Whether the publisher starts from exactly the deployed address. A managed
/// publisher names the root of its opened journal. Its present address may be
/// newer and is never compared here.
#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
fn pinned_origin(
    generation: u64,
    locator: &str,
    fixed: Option<(u64, Option<&str>)>,
    managed: Option<&RouteVersion>,
) -> bool {
    match (fixed, managed) {
        (Some((actual, expected)), None) => actual == generation && expected == Some(locator),
        (None, Some(genesis)) => genesis.generation == generation && genesis.locator == locator,
        _ => false,
    }
}

/// `managed` is the genesis of the opened Client journal. Exactly one of the
/// two publishers must exist.
#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
pub(crate) fn gateway_pins(
    identity: &harw_node_transport::NodeIdentity,
    peers_text: &str,
    fixed: Option<&crate::onion_identity::client::Prepared>,
    managed: Option<&RouteVersion>,
) -> Result<(), String> {
    let Some(active) = ACTIVE.get() else {
        return Ok(());
    };
    let Entry::Gateway {
        node,
        key,
        peers,
        locator,
        generation,
        ..
    } = active.deployment.entry()
    else {
        return Err(REFUSED.into());
    };
    let expected = fixed
        .and_then(|pin| pin.config.expected_locator.as_ref())
        .map(ToString::to_string);
    let fixed = fixed.map(|pin| (pin.generation.get(), expected.as_deref()));
    if !current()
        || &identity.node_id != node
        || harw_node_transport::node_key_fingerprint(&identity.public_key) != Some(*key.as_bytes())
        || ContentDigest::of(peers_text.as_bytes()) != *peers
        || !pinned_origin(generation.get(), locator, fixed, managed)
    {
        return Err(REFUSED.into());
    }
    Ok(())
}

#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
pub(crate) fn activate(
    embedded: EmbeddedUia,
    agent: harw_runtime::EmbeddedAgent,
) -> Result<(), String> {
    if !current() || gateway_profile().is_none() {
        return Err(REFUSED.into());
    }
    super::EMBEDDED.set(embedded).map_err(|_| REFUSED)?;
    GATEWAY.set(Arc::new(agent)).map_err(|_| REFUSED.into())
}

#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
pub(crate) fn gateway_agent() -> Option<Arc<harw_runtime::EmbeddedAgent>> {
    GATEWAY.get().cloned()
}

#[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
pub(crate) fn gateway_mounted() -> bool {
    if ACTIVE.get().is_none() {
        return true;
    }
    current()
        && GATEWAY.get().is_some_and(|agent| {
            harw_runtime::deployment::admit_embedded_agent_transport(Some(agent), gateway_profile())
                .is_ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_rollover_flags_need_the_hosted_attachment() {
        assert!(rollover_admitted(false));
        assert_eq!(rollover_admitted(true), cfg!(feature = "onion"));
    }

    #[cfg(any(feature = "eop-client-gateway", feature = "eop-dual-plane"))]
    #[test]
    fn exactly_one_publisher_starts_at_the_deployed_address() {
        let genesis = |generation, locator: &str| RouteVersion {
            generation,
            locator: locator.into(),
        };
        let root = genesis(2, "deployed");
        assert!(pinned_origin(
            2,
            "deployed",
            Some((2, Some("deployed"))),
            None
        ));
        assert!(pinned_origin(2, "deployed", None, Some(&root)));
        assert!(!pinned_origin(2, "deployed", None, None));
        assert!(!pinned_origin(
            2,
            "deployed",
            Some((2, Some("deployed"))),
            Some(&root)
        ));
        for wrong in [
            genesis(1, "deployed"),
            genesis(3, "deployed"),
            genesis(2, "other"),
        ] {
            assert!(!pinned_origin(2, "deployed", None, Some(&wrong)));
        }
        for wrong in [(1, Some("deployed")), (2, Some("other")), (2, None)] {
            assert!(!pinned_origin(2, "deployed", Some(wrong), None));
        }
    }
}
