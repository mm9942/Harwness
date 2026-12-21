//! MCP-Server als Agent-Werkzeuge der Wurzelsitzung.
//!
//! [`McpContributor`] verbindet nur aktivierte Server mit expliziter
//! Freigabe für den aktuellen Einstieg und die aktuelle Sandbox. Die
//! Werkzeuge heißen `mcp.<server>.<tool>`. Der Executor prüft bei jedem
//! Aufruf den Zielhost und die Netzwerkberechtigung oder die Berechtigungen
//! für den isolierten Prozess und das gebundene Arbeitsverzeichnis.
//!
//! # Laufzeit
//! Die Montage wird außerhalb jedes Tokio-Kontexts gebaut, die TUI startet
//! ihren Runtime erst danach. MCP-Verbindungen (Pipes, HTTP-Pool) brauchen
//! aber einen Reaktor, der die ganze Sitzung lebt: sie entstehen deshalb auf
//! einem eigenen, prozessweiten Runtime ([`mcp_runtime`]) und werden von dort
//! aus getrieben, egal aus welchem Runtime ein Werkzeugaufruf sie pollt.
//!
//! # Fehler
//! Ein nicht erreichbarer oder falsch konfigurierter Server ist nie ein
//! Montagefehler: er fehlt schlicht in der Werkzeugliste und wird per
//! `tracing::warn!` gemeldet.

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use harw_authority::{Permission, SandboxSpec};
use harw_sandbox::BwrapLauncher;
use secrecy::ExposeSecret as _;

use crate::spec::EntryKind;

use harw_config::{McpServerToml, McpTransportToml, ResolvedConfig, SecretRef};
use harw_mcp_client::tool_bridge::{McpEndpoint, McpServerSpec, McpToolProvider};

use crate::contributors::{AssemblyContributor, AssemblyInputs, AssemblyParts};
use crate::error::RuntimeResult;

/// Obergrenze für den gesamten Verbindungsaufbau aller Server.
const CONNECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);

/// Prozessweiter Runtime, auf dem alle MCP-Verbindungen leben.
fn mcp_runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("harw-mcp")
                .enable_all()
                .build()
                .map_err(|error| tracing::warn!(%error, "mcp.runtime_unavailable"))
                .ok()
        })
        .as_ref()
}

/// No fallback to a different backend, external CLI login or anonymous session.
fn resolve_token(home: &Path, reference: &SecretRef) -> Option<Vec<u8>> {
    let value = match reference {
        SecretRef::Env(name) => std::env::var(name).ok()?,
        SecretRef::File(_) | SecretRef::FileJson { .. } => {
            harw_provider_http::resolve_local_credential_file(Some(home), reference)
                .ok()?
                .expose_secret()
                .to_owned()
        }
        SecretRef::Keyring(_) | SecretRef::Secrets(_) => return None,
    };
    let token = value.trim().as_bytes();
    (!token.is_empty() && token.len() <= 8192 && token.iter().all(u8::is_ascii_graphic))
        .then(|| token.to_vec())
}

/// Build only the MCP sessions admitted by this specific root. An open
/// research GET policy never authorizes MCP POST or credential resolution.
#[must_use]
pub fn server_specs(
    config: &ResolvedConfig,
    entry: EntryKind,
    home: &Path,
    sandbox: &SandboxSpec,
) -> Vec<McpServerSpec> {
    if !matches!(entry, EntryKind::Tui | EntryKind::OneShot) {
        return Vec::new();
    }
    let mut specs = Vec::new();
    for (key, server) in &config.mcps {
        if !server.enabled {
            continue;
        }
        let name = if server.name.trim().is_empty() {
            key
        } else {
            &server.name
        };
        if let Some(endpoint) = allowed_endpoint(config, home, sandbox, server) {
            specs.push(McpServerSpec {
                name: name.clone(),
                endpoint,
                allowed_tools: server.tools.clone(),
            });
        } else {
            // Neither a locator nor a credential reference belongs in logs.
            tracing::warn!("mcp.server_not_admitted");
        }
    }
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    specs
}

fn allowed_endpoint(
    config: &ResolvedConfig,
    home: &Path,
    sandbox: &SandboxSpec,
    server: &McpServerToml,
) -> Option<McpEndpoint> {
    match server.transport {
        McpTransportToml::StreamableHttp => {
            if !sandbox.permissions().contains(Permission::NetworkAccess)
                || server.command.is_some()
                || !server.args.is_empty()
            {
                return None;
            }
            let url = server.url.as_deref()?;
            let host = harw_mcp_client::endpoint_host(url, false).ok()?;
            let local = host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !config
                .network
                .allow_hosts
                .iter()
                .any(|entry| entry.trim().eq_ignore_ascii_case(&host))
                || !sandbox
                    .network_scope()
                    .hosts()
                    .any(|entry| entry.eq_ignore_ascii_case(&host))
                || !sandbox.network_scope().allows(&host)
                || (local && !config.network.allow_private)
            {
                return None;
            }
            let token = match &server.auth {
                None => None,
                Some(reference) => {
                    // A server-side login or inference credential does not
                    // double as an outbound tool credential.
                    if config
                        .providers
                        .values()
                        .any(|p| p.auth.as_ref() == Some(reference))
                        || config
                            .auth
                            .credential_pool
                            .values()
                            .flatten()
                            .any(|entry| &entry.secret == reference)
                        || config.mcps.values().any(|other| {
                            other.enabled
                                && other.auth.as_ref() == Some(reference)
                                && other.url != server.url
                        })
                    {
                        return None;
                    }
                    let listener = &config.harness.mcp_listener;
                    let principal = listener
                        .principals
                        .iter()
                        .any(|p| &p.credential_ref == reference);
                    if local {
                        let address = listener.listen_addr.parse::<std::net::SocketAddr>().ok()?;
                        if !principal
                            || !listener.enabled
                            || listener.path != "/mcp"
                            || !address.ip().is_loopback()
                            || address.port() == 0
                            || url != format!("http://{address}/mcp")
                        {
                            return None;
                        }
                        return Some(McpEndpoint::LocalListener {
                            address,
                            token: resolve_token(home, reference)?,
                        });
                    }
                    if principal {
                        return None;
                    }
                    Some(resolve_token(home, reference)?)
                }
            };
            Some(McpEndpoint::Http {
                url: url.to_owned(),
                token,
            })
        }
        McpTransportToml::Stdio => {
            isolated_stdio(home, sandbox, server, &BwrapLauncher::discover().ok()?)
        }
    }
}

fn isolated_stdio(
    home: &Path,
    sandbox: &SandboxSpec,
    server: &McpServerToml,
    launcher: &BwrapLauncher,
) -> Option<McpEndpoint> {
    if !sandbox.permissions().contains(Permission::ExecuteProcess)
        || !sandbox.permissions().contains(Permission::ReadWorkspace)
        || server.auth.is_some()
        || server.url.is_some()
    {
        return None;
    }
    let workspace = sandbox.workspace().canonical_root();
    let home = home.canonicalize().ok()?;
    if home.starts_with(workspace) || workspace.starts_with(&home) {
        return None;
    }
    let command = server
        .command
        .as_deref()
        .filter(|command| !command.trim().is_empty())?;
    let invocation: Vec<OsString> = std::iter::once(OsString::from(command))
        .chain(server.args.iter().map(|arg| OsString::from(arg.as_str())))
        .collect();
    let plan = launcher.plan_read_only(sandbox, &[], &invocation).ok()?;
    Some(McpEndpoint::IsolatedStdio {
        command: launcher.executable().to_str()?.to_owned(),
        args: plan
            .args()
            .iter()
            .map(|arg| arg.to_str().map(str::to_owned))
            .collect::<Option<_>>()?,
        workspace: workspace.to_owned(),
    })
}

/// Verbindet alle Specs auf dem MCP-Runtime (von einem Hilfsthread aus, damit
/// auch ein Aufruf aus einem laufenden Tokio-Kontext nicht blockiert).
fn connect_blocking(specs: Vec<McpServerSpec>) -> Option<Arc<McpToolProvider>> {
    let runtime = mcp_runtime()?;
    let handle = runtime.handle().clone();
    let (provider, warnings) = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                handle.block_on(async move {
                    tokio::time::timeout(
                        CONNECT_BUDGET,
                        McpToolProvider::connect(specs, "harw", env!("CARGO_PKG_VERSION")),
                    )
                    .await
                    .ok()
                })
            })
            .join()
            .ok()
            .flatten()
    })?;
    if !warnings.is_empty() {
        tracing::warn!(count = warnings.len(), "mcp.server_warnings");
    }
    Some(Arc::new(provider))
}

/// Steuert die MCP-Werkzeuge der konfigurierten Server bei.
#[derive(Debug, Default)]
pub struct McpContributor;

impl AssemblyContributor for McpContributor {
    fn contribute(
        &self,
        inputs: &AssemblyInputs<'_>,
        parts: &mut AssemblyParts,
    ) -> RuntimeResult<()> {
        let specs = server_specs(
            inputs.config,
            inputs.spec.entry,
            &inputs.spec.home,
            &inputs.spawn_context.sandbox,
        );
        if specs.is_empty() {
            return Ok(());
        }
        let Some(provider) = connect_blocking(specs) else {
            tracing::warn!("mcp.connect_failed_or_timed_out");
            return Ok(());
        };
        let names = provider.tool_names();
        if names.is_empty() {
            return Ok(());
        }
        tracing::info!(tools = names.len(), "mcp.tools_registered");
        let registry = std::mem::take(&mut parts.registry);
        parts.registry = registry.tool_provider(provider);
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod fixture;
