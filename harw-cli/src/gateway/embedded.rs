//! Foreground, always-on native ClientGateway and DualPlane entry.
//! This mounts the existing SessionHost and no unrelated gateway services.
use std::{path::PathBuf, sync::Arc, time::Duration};

use harw_onion::OnionPublisherStatus;
use harw_runtime::{
    EmbeddedAgent,
    deployment::network::{Deployment, Entry, GatewayRoute},
};

use super::{
    GatewayEntry, channel_principal, gateway_assembly, open_gateway_secret_resolver,
    refuse_isolated_workspace, shutdown_signal,
};
use crate::{
    embedded_uia::{EmbeddedUia, profiled},
    session_listener::{ONION_STARTUP_TIMEOUT, OnionPublicationStatus},
    session_serve_remote::{EmbeddedPublication, RemoteIngress},
};

const REFUSED: &str = "embedded gateway publication or operator authority unavailable";

#[cfg(feature = "eop-dual-plane")]
#[path = "embedded/children.rs"]
pub(super) mod children;
#[cfg(feature = "eop-dual-plane")]
#[path = "embedded/worker_launch.rs"]
mod worker_launch;

/// Channels, hosts and stores that no embedded gateway may be given.
const REFUSED_NAMES: [&str; 16] = [
    "HARW_AGENT_INTERNAL_CONFIG",
    "HARW_AGENT_INTERNAL_BROKER_CONFIG",
    "HARW_AGENT_INTERNAL_TOOLS",
    "HARW_R18_AGENT_TOOLS",
    "HARW_FLEET_WORKER_CONFIG",
    "HARW_ONION_TERMINAL_CONFIG",
    "HARW_ONION_OPERATOR_COMMAND_CONFIG",
    "HARW_DIRECT_OWNER_STATUS_INSTANCE",
    "HARW_DIRECT_OWNER_PLACEMENT",
    "HARW_PRIVATE_REMOTE_WRITER",
    "HARW_PRIVATE_WRITER_CREATE_RECEIPTS",
    "HARW_PRIVATE_WRITER_READINESS",
    "HARW_CLOUD_LIBRARY_KEY_FILE",
    "HARW_CLOUD_ASSISTANT_KEY_FILE",
    "HARW_CLOUD_FILES_OWNER_ROOT",
    "HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE",
];

/// Whether the environment asks only for services this entry deploys. An
/// address rollover changes no service, so its configuration is admitted.
/// Its Internal half needs the deployed Internal settings.
fn environment_admitted(internal: bool, set: impl Fn(&str) -> bool) -> bool {
    internal == set("HARW_INTERNAL_PROBE_CONFIG")
        && (internal
            || ![
                "HARW_SEALED_CHILD_INFO_CONFIG",
                "HARW_INTERNAL_ATTEMPT_DIRECTORY",
                "HARW_AGENT_INTERNAL_ROLLOVER_CONFIG",
            ]
            .into_iter()
            .any(&set))
        && !REFUSED_NAMES.into_iter().any(&set)
}

fn check_entry(section: &harw_config::SessionListenerSection, entry: &Entry) -> Result<(), String> {
    let Entry::Gateway {
        node,
        internal_settings,
        always_on: true,
        ..
    } = entry
    else {
        return Err(REFUSED.into());
    };
    if !section.enabled
        || !section.onion
        || !section.onion_only
        || section.node_id.as_deref() != Some(node.as_str())
        || section.shared_socket_tenant.is_some()
        || !environment_admitted(internal_settings.is_some(), |name| {
            std::env::var_os(name).is_some()
        })
    {
        return Err(REFUSED.into());
    }
    Ok(())
}

pub(crate) fn run(
    home: PathBuf,
    deployment: Arc<Deployment>,
    embedded: EmbeddedUia,
) -> Result<(), String> {
    let bundle =
        harw_agent_artifact::Bundle::from_artifact(&embedded.artifact).map_err(|_| REFUSED)?;
    let agent = EmbeddedAgent::from_bundle(bundle, &embedded.artifact).map_err(|_| REFUSED)?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    refuse_isolated_workspace(&home, &cwd)?;
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))
        .map_err(|error| error.to_string())?;
    let sessions_root = crate::runtime_entry::profile_sessions_root(&home)?;
    // Prepare the same configured provider as an ordinary gateway. This
    // assembly owns no publisher, root session, scheduler or worker.
    let principal = channel_principal(GatewayEntry::Dream, "");
    let (resolver, preliminary) =
        open_gateway_secret_resolver(GatewayEntry::Dream, &home, &cwd, &principal)?;
    check_entry(&preliminary.harness.session_listener, deployment.entry())?;
    let assembly = gateway_assembly(
        GatewayEntry::Dream,
        &home,
        &cwd,
        principal,
        Arc::new(harw_runtime::dream_run::build_dream_state_store(
            &sessions_root,
        )),
        resolver,
    )?;
    let config = assembly.config();
    let section = &config.harness.session_listener;
    check_entry(section, deployment.entry())?;
    if !profiled::current() {
        return Err(REFUSED.into());
    }
    // Hosted sessions run permitted commands only through this port.
    crate::chat::install_command_port(&home, &config.harness.jobs);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let state = profile.join(crate::session_serve::STATE_DIR_NAME);
        let ingress = crate::session_listener::start_from_config(
            section,
            config.infrastructure.as_ref(),
            &state,
            &home,
            &cwd,
            Arc::clone(assembly.model()),
            None,
        )
        .await?;
        let result = tokio::select! {
            biased;
            () = shutdown_signal() => Ok(()),
            () = profiled::withdrawn() => Err(REFUSED.into()),
            result = serve(&ingress, deployment, agent, embedded) => result,
        };
        // A worker this gateway started ends before its host does.
        #[cfg(feature = "eop-dual-plane")]
        worker_launch::drain().await;
        ingress.shutdown_gateway().await;
        result
    })
}

async fn published(status: &mut OnionPublicationStatus) -> Result<(), String> {
    loop {
        match status.borrow_and_update().clone() {
            OnionPublisherStatus::Published(launch) if launch.is_live() => return Ok(()),
            OnionPublisherStatus::Starting | OnionPublisherStatus::Publishing(_) => {}
            _ => return Err(REFUSED.into()),
        }
        status.changed().await.map_err(|_| REFUSED)?;
    }
}

/// A managed publication may move on to a higher signed generation. A fixed
/// one stays bound to its exact launch.
fn route(publication: EmbeddedPublication) -> GatewayRoute {
    match publication.managed {
        None => GatewayRoute::Fixed(publication.status),
        Some((genesis, current)) => GatewayRoute::Managed { genesis, current },
    }
}

async fn serve(
    ingress: &RemoteIngress,
    deployment: Arc<Deployment>,
    agent: EmbeddedAgent,
    embedded: EmbeddedUia,
) -> Result<(), String> {
    let (mut client, mut internal) = ingress.embedded_publications().ok_or(REFUSED)?;
    tokio::time::timeout(ONION_STARTUP_TIMEOUT, async {
        published(&mut client.status).await?;
        if let Some(internal) = &mut internal {
            published(&mut internal.status).await?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| REFUSED)??;
    #[cfg(feature = "eop-dual-plane")]
    let gateway = internal
        .as_ref()
        .map(|internal| worker_launch::Gateway::new(ingress.host.clone(), internal));
    let mounted = deployment
        .mount_gateway(agent, route(client), internal.map(route))
        .map_err(|_| REFUSED)?;
    // Whatever an earlier process left running is settled before this gateway
    // serves anything.
    #[cfg(feature = "eop-dual-plane")]
    if let Some(profile) = children::launch_profile() {
        worker_launch::recover(profile).await;
        if !gateway.is_some_and(worker_launch::Gateway::install) {
            return Err(REFUSED.into());
        }
    }
    profiled::activate(embedded, mounted)?;
    while profiled::gateway_mounted() && ingress.embedded_publications().is_some() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(REFUSED.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLLOVER: &str = "HARW_ONION_ROLLOVER_CONFIG";
    const INTERNAL_ROLLOVER: &str = "HARW_AGENT_INTERNAL_ROLLOVER_CONFIG";
    const PROBE: &str = "HARW_INTERNAL_PROBE_CONFIG";

    fn admitted(internal: bool, names: &[&str]) -> bool {
        environment_admitted(internal, |name| names.contains(&name))
    }

    #[test]
    fn address_rollovers_are_admitted_for_deployed_planes_only() {
        assert!(admitted(false, &[]));
        assert!(admitted(false, &[ROLLOVER]));
        assert!(admitted(true, &[PROBE]));
        assert!(admitted(true, &[PROBE, ROLLOVER, INTERNAL_ROLLOVER]));
        assert!(!admitted(false, &[INTERNAL_ROLLOVER]));
        assert!(!admitted(false, &[PROBE]));
        assert!(!admitted(true, &[ROLLOVER, INTERNAL_ROLLOVER]));
    }

    #[test]
    fn every_other_service_stays_refused() {
        for name in REFUSED_NAMES {
            assert!(!admitted(false, &[name]), "{name}");
            assert!(!admitted(true, &[PROBE, name]), "{name}");
        }
        for name in [
            "HARW_SEALED_CHILD_INFO_CONFIG",
            "HARW_INTERNAL_ATTEMPT_DIRECTORY",
        ] {
            assert!(!admitted(false, &[name]), "{name}");
            assert!(admitted(true, &[PROBE, name]), "{name}");
        }
    }
}
