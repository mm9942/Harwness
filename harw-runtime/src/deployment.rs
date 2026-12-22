//! Deployment-/Kompositionsprofile (Cloud-Home-Plan, Schritt H1/W1).
//!
//! # Verantwortung
//! Ein [`DeploymentProfile`] wählt, **welche Dienste ein Prozess montiert**
//! (Coding, Cloud Hub, Worker Hub, Container Hub, Compile Hub). Es ist kein
//! Agenten-Rechteprofil und ersetzt weder `EntryProfile` noch `RegistryProfile`
//! noch die Agenten-IR: es legt nur fest, welche Backends ein Dienstprozess
//! überhaupt besitzen darf (Obergrenze). Rechte entstehen weiter aus dem
//! Schnitt von Aufrufer, Manifest, Knoten-Policy, Job und Sandbox.
//!
//! Zwei feste Tabellen: [`DeploymentProfile::mounts`] (montierte Dienste) und
//! [`DeploymentProfile::denied`] (ausdrücklich verbotene Dienste). Die Tests
//! erzwingen, dass sich beide nie überschneiden und dass der Cloud Hub keinen
//! Ausführungs-Backend-Dienst besitzt.

//! Builders check the service ceiling before mounting local execution.

use std::fmt;

use crate::{RuntimeError, RuntimeResult};
pub use harw_agent_artifact::{TransportManifest, TransportProfile};

#[cfg(all(
    target_os = "linux",
    any(feature = "eop-client", feature = "eop-agent-outbound")
))]
pub mod network;

#[cfg(feature = "cloud-workload-placement")]
pub mod cloud_compile_handoff;
#[cfg(feature = "cloud-workload-placement")]
pub mod cloud_placement;
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
pub mod worker_ipc;
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
pub mod worker_mount;
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
pub mod worker_project;
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
pub mod worker_provider;

/// Ein montierbarer Dienst, grob nach Autoritätsklasse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Service {
    /// Terminal-/Attach-Oberfläche (reiner Client).
    Tui,
    /// Modell-Provider-Clients.
    ProviderClients,
    /// Client für `SessionPort` (Attach/Reconnect).
    SessionPortClient,
    /// Lokaler Job-Client/-Manager.
    JobClient,
    /// Entwicklungs-Werkzeugregister (fs, Suche, Shell im Sandbox-Rahmen).
    DevToolRegistry,
    /// Identität und Policy-Verwaltung des Hubs.
    IdentityPolicy,
    /// Sitzungsverzeichnis und Routing.
    SessionDirectory,
    /// Knotenregister.
    NodeRegistry,
    /// Hostet Sitzungen (Single Writer) über `SessionPort`.
    SessionHost,
    /// Worker-Boot und Agenten-/Prozess-Worker.
    WorkerBoot,
    /// Rootless-Container-/Zell-Lebenszyklus.
    ContainerRuntime,
    /// Build-/Test-/Lint-Lauf mit eigener Lane.
    CompileLane,
    /// Schreibzugriff auf einen Workspace.
    WorkspaceWrite,
    /// Generische Host-Shell außerhalb einer Sandbox.
    HostShell,
    /// Container-Engine-Socket (Zugriff auf die Engine selbst).
    ContainerEngineSocket,
}

impl Service {
    /// `true` für Dienste, die Code ausführen oder Host-Zustand verändern können.
    #[must_use]
    pub const fn is_execution_backend(self) -> bool {
        matches!(
            self,
            Self::WorkerBoot
                | Self::ContainerRuntime
                | Self::CompileLane
                | Self::WorkspaceWrite
                | Self::HostShell
                | Self::ContainerEngineSocket
        )
    }
}

/// Kompositionsprofil eines Prozesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DeploymentProfile {
    /// Interaktive Entwicklung auf dem eigenen Gerät.
    Coding,
    /// Identität, Verzeichnis, Policy, Routing; keine Ausführung.
    CloudHub,
    /// Beschränkte Agenten-/Prozess-Jobs.
    WorkerHub,
    /// Rootless-Container-Zellen.
    ContainerHub,
    /// Reproduzierbare Builds, Tests, Lint.
    CompileHub,
}

impl DeploymentProfile {
    /// Alle Profile; ein Test hält die Liste vollständig.
    pub const ALL: [Self; 5] = [
        Self::Coding,
        Self::CloudHub,
        Self::WorkerHub,
        Self::ContainerHub,
        Self::CompileHub,
    ];

    /// Stabiler Kurzname (Konfiguration, Logs).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::CloudHub => "cloud-hub",
            Self::WorkerHub => "worker-hub",
            Self::ContainerHub => "container-hub",
            Self::CompileHub => "compile-hub",
        }
    }

    /// Parst den Kurznamen exakt (keine Aliase, keine Groß-/Kleinschreibung).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == raw)
    }

    /// Dienste, die dieses Profil montiert.
    #[must_use]
    pub const fn mounts(self) -> &'static [Service] {
        match self {
            Self::Coding => &[
                Service::Tui,
                Service::ProviderClients,
                Service::SessionPortClient,
                Service::JobClient,
                Service::DevToolRegistry,
                Service::WorkspaceWrite,
            ],
            Self::CloudHub => &[
                Service::IdentityPolicy,
                Service::SessionDirectory,
                Service::NodeRegistry,
                Service::SessionHost,
            ],
            Self::WorkerHub => &[Service::JobClient, Service::WorkerBoot],
            Self::ContainerHub => &[
                Service::JobClient,
                Service::WorkerBoot,
                Service::ContainerRuntime,
            ],
            Self::CompileHub => &[Service::JobClient, Service::CompileLane],
        }
    }

    /// Dienste, die dieses Profil nie besitzen darf, auch nicht über Konfiguration.
    #[must_use]
    pub const fn denied(self) -> &'static [Service] {
        match self {
            Self::Coding => &[Service::ContainerEngineSocket],
            Self::CloudHub => &[
                Service::WorkerBoot,
                Service::ContainerRuntime,
                Service::CompileLane,
                Service::WorkspaceWrite,
                Service::HostShell,
                Service::ContainerEngineSocket,
            ],
            Self::WorkerHub | Self::CompileHub => &[
                Service::HostShell,
                Service::ContainerEngineSocket,
                Service::IdentityPolicy,
            ],
            Self::ContainerHub => &[Service::HostShell, Service::ContainerEngineSocket],
        }
    }

    /// `true`, wenn dieses Profil `service` montiert.
    #[must_use]
    pub fn mounts_service(self, service: Service) -> bool {
        self.mounts().contains(&service)
    }

    /// Refuses a factory that would mount a service outside this role.
    ///
    /// # Errors
    /// The profile does not mount the requested service.
    pub fn require_service(self, service: Service) -> RuntimeResult<()> {
        if self.mounts_service(service) {
            Ok(())
        } else {
            Err(RuntimeError::Config {
                detail: format!("deployment profile {self} cannot mount {service:?}"),
            })
        }
    }

    /// Ob zwei Profile im selben Prozess kombiniert werden dürfen. Der Cloud Hub
    /// wird nie mit einem Ausführungsprofil kombiniert; ein Profil ist stets mit
    /// sich selbst verträglich. Jede Kombination wird zusätzlich gegen die
    /// Verbotslisten beider Seiten geprüft.
    #[must_use]
    pub fn compatible_with(self, other: Self) -> bool {
        if self == other {
            return true;
        }
        if self == Self::CloudHub || other == Self::CloudHub {
            return false;
        }
        let clash = |a: Self, b: Self| a.mounts().iter().any(|s| b.denied().contains(s));
        !clash(self, other) && !clash(other, self)
    }
}

impl fmt::Display for DeploymentProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Checks the services unconditionally mounted by the local session factory.
///
/// # Errors
/// The deployment profile does not mount a prerequisite of the factory.
pub fn admit_local_assembly(profile: DeploymentProfile) -> RuntimeResult<()> {
    for service in [Service::DevToolRegistry, Service::ProviderClients] {
        profile.require_service(service)?;
    }
    Ok(())
}

/// Availability in the executable that calls the runtime. No service is
/// started when this information is queried.
#[must_use]
pub fn compiled_transport_profiles() -> Vec<TransportProfile> {
    use TransportProfile::*;
    TransportProfile::ALL
        .into_iter()
        .filter(|profile| match profile {
            Offline => true,
            Client => cfg!(feature = "eop-client"),
            AgentOutbound => cfg!(feature = "eop-agent-outbound"),
            AgentPeer => cfg!(feature = "eop-agent-peer"),
            ClientGateway => cfg!(feature = "eop-client-gateway"),
            DualPlane => cfg!(feature = "eop-dual-plane"),
            LocalBroker => cfg!(feature = "eop-local-broker") && cfg!(target_os = "linux"),
        })
        .collect()
}

/// Parses the operator-owned selection for a deployed executable. Project
/// config and bundle bytes do not configure a process.
///
/// # Errors
/// A malformed or non-UTF-8 operator setting.
fn configured_embedded_transport() -> RuntimeResult<Option<TransportProfile>> {
    match std::env::var("HARW_EMBEDDED_TRANSPORT_PROFILE") {
        Ok(value) => value.parse().map(Some).map_err(
            |error: harw_agent_artifact::UnknownTransportProfile| RuntimeError::Config {
                detail: error.to_string(),
            },
        ),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(RuntimeError::Config {
            detail: "HARW_EMBEDDED_TRANSPORT_PROFILE is not UTF-8".to_owned(),
        }),
    }
}

/// Resolves build availability and trusted deployment selection. An entry
/// point still has to construct and authenticate the selected transport.
///
/// # Errors
/// The required transport is uncompiled or differs from deployment.
pub fn selected_deployed_transport(
    manifest: Option<TransportManifest>,
) -> RuntimeResult<Option<TransportProfile>> {
    selected_transport(manifest, configured_embedded_transport()?)
}

fn selected_transport(
    manifest: Option<TransportManifest>,
    configured: Option<TransportProfile>,
) -> RuntimeResult<Option<TransportProfile>> {
    let Some(profile) = manifest.map(|manifest| manifest.profile).or(configured) else {
        return Ok(None);
    };
    let refuse = |reason| RuntimeError::Config {
        detail: format!("embedded transport profile {profile} {reason}"),
    };
    if !compiled_transport_profiles().contains(&profile) {
        return Err(refuse("is not compiled into this executable"));
    }
    if configured.unwrap_or(TransportProfile::Offline) != profile {
        return Err(refuse("is not enabled by deployment configuration"));
    }
    Ok(Some(profile))
}

fn require_local_mount(profile: Option<TransportProfile>) -> RuntimeResult<()> {
    match profile {
        None | Some(TransportProfile::Offline) => Ok(()),
        Some(profile) => Err(RuntimeError::Config {
            detail: format!(
                "embedded transport profile {profile} has no authenticated mount in this local factory"
            ),
        }),
    }
}

/// Checks the transport of a local executable against its deployment setting.
///
/// # Errors
/// The configuration is malformed or cannot satisfy the manifest.
pub fn admit_deployed_local_transport(
    manifest: Option<TransportManifest>,
) -> RuntimeResult<Option<TransportProfile>> {
    let selected = selected_deployed_transport(manifest)?;
    require_local_mount(selected)?;
    Ok(selected)
}

/// Checks a local factory that owns no external session/agent transport.
///
/// # Errors
/// The required transport is uncompiled, unconfigured or unmounted.
pub fn admit_local_embedded_transport(
    manifest: Option<TransportManifest>,
    configured: Option<TransportProfile>,
) -> RuntimeResult<()> {
    require_local_mount(selected_transport(manifest, configured)?)
}

/// Verifies an embedded artifact and its actual bound mount at a factory.
///
/// # Errors
/// The profile is unavailable or has no live evidence for this artifact.
pub fn admit_embedded_agent_transport(
    agent: Option<&crate::EmbeddedAgent>,
    configured: Option<TransportProfile>,
) -> RuntimeResult<()> {
    let selected = selected_transport(agent.and_then(crate::EmbeddedAgent::transport), configured)?;
    #[cfg(all(target_os = "linux", feature = "eop-client-gateway"))]
    if matches!(
        selected,
        Some(TransportProfile::ClientGateway | TransportProfile::DualPlane)
    ) && agent.is_some_and(crate::EmbeddedAgent::has_gateway_mount)
    {
        return Ok(());
    }
    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    if matches!(
        selected,
        Some(TransportProfile::AgentOutbound | TransportProfile::AgentPeer)
    ) && agent.is_some_and(crate::EmbeddedAgent::has_network_mount)
    {
        return Ok(());
    }
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    if selected == Some(TransportProfile::LocalBroker)
        && agent.is_some_and(crate::EmbeddedAgent::has_worker_mount)
    {
        return Ok(());
    }
    require_local_mount(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};

    fn ensure(cond: bool, msg: &str) -> TestResult {
        if cond {
            Ok(())
        } else {
            Err(TestError::Unexpected(msg.to_owned()))
        }
    }

    #[test]
    fn explicit_transport_still_needs_a_mount_with_legacy_bundles() -> TestResult {
        ensure(
            admit_local_embedded_transport(None, None).is_ok(),
            "a legacy bundle with no deployment selection still runs",
        )?;
        ensure(
            admit_local_embedded_transport(None, Some(TransportProfile::Offline)).is_ok(),
            "the offline local mount is sufficient",
        )?;
        ensure(
            admit_local_embedded_transport(None, Some(TransportProfile::AgentOutbound)).is_err(),
            "explicit outbound selection cannot start a local factory without its mount",
        )
    }

    #[test]
    fn all_lists_every_variant_and_names_round_trip() -> TestResult {
        // Exhaustiv: ein neues Profil muss hier und in `ALL` auftauchen.
        for p in DeploymentProfile::ALL {
            match p {
                DeploymentProfile::Coding
                | DeploymentProfile::CloudHub
                | DeploymentProfile::WorkerHub
                | DeploymentProfile::ContainerHub
                | DeploymentProfile::CompileHub => {}
            }
            ensure(
                DeploymentProfile::parse(p.as_str()) == Some(p),
                "round trip",
            )?;
        }
        ensure(
            DeploymentProfile::parse("Coding").is_none(),
            "case sensitive",
        )?;
        ensure(DeploymentProfile::parse("hub").is_none(), "no aliases")
    }

    #[test]
    fn mounts_and_denied_never_overlap() -> TestResult {
        for p in DeploymentProfile::ALL {
            for s in p.mounts() {
                ensure(!p.denied().contains(s), "a mounted service is also denied")?;
            }
        }
        Ok(())
    }

    #[test]
    fn cloud_hub_has_no_execution_backend() -> TestResult {
        let hub = DeploymentProfile::CloudHub;
        ensure(
            hub.mounts().iter().all(|s| !s.is_execution_backend()),
            "cloud hub mounts an execution backend",
        )?;
        for s in [
            Service::WorkerBoot,
            Service::ContainerRuntime,
            Service::CompileLane,
            Service::WorkspaceWrite,
            Service::HostShell,
            Service::ContainerEngineSocket,
        ] {
            ensure(
                hub.denied().contains(&s),
                "cloud hub must deny every execution backend",
            )?;
        }
        Ok(())
    }

    #[test]
    fn no_profile_mounts_host_shell_or_engine_socket() -> TestResult {
        for p in DeploymentProfile::ALL {
            ensure(!p.mounts_service(Service::HostShell), "host shell mounted")?;
            ensure(
                !p.mounts_service(Service::ContainerEngineSocket),
                "engine socket mounted",
            )?;
            ensure(
                p.denied().contains(&Service::ContainerEngineSocket),
                "engine socket not denied",
            )?;
        }
        Ok(())
    }

    #[test]
    fn only_the_intended_profile_mounts_its_privileged_service() -> TestResult {
        for p in DeploymentProfile::ALL {
            let compile = p.mounts_service(Service::CompileLane);
            ensure(
                compile == (p == DeploymentProfile::CompileHub),
                "compile lane",
            )?;
            let container = p.mounts_service(Service::ContainerRuntime);
            ensure(
                container == (p == DeploymentProfile::ContainerHub),
                "container runtime",
            )?;
            let directory = p.mounts_service(Service::SessionDirectory);
            ensure(
                directory == (p == DeploymentProfile::CloudHub),
                "session directory",
            )?;
        }
        Ok(())
    }

    #[test]
    fn combinations_follow_the_rules() -> TestResult {
        use DeploymentProfile::{CloudHub, Coding, CompileHub, ContainerHub, WorkerHub};
        for p in DeploymentProfile::ALL {
            ensure(p.compatible_with(p), "self compatible")?;
        }
        for p in [Coding, WorkerHub, ContainerHub, CompileHub] {
            ensure(
                !CloudHub.compatible_with(p) && !p.compatible_with(CloudHub),
                "cloud hub is never combined",
            )?;
        }
        ensure(
            WorkerHub.compatible_with(CompileHub),
            "worker + compile (e.g. the Pi)",
        )?;
        ensure(
            ContainerHub.compatible_with(WorkerHub),
            "container + worker",
        )?;
        for a in DeploymentProfile::ALL {
            for b in DeploymentProfile::ALL {
                ensure(a.compatible_with(b) == b.compatible_with(a), "symmetric")?;
            }
        }
        Ok(())
    }
}
