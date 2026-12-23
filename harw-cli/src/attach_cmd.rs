//! `harw attach`: an eine Host-Sitzung über `harw-session-remote` anhängen
//! (W00 W04/W06, Scope S09).
//!
//! Endpoint-Auflösung: `--socket PATH`, sonst `--host ALIAS` (lokaler
//! Alias-Speicher, S07), sonst der Standard-Socket
//! `$XDG_RUNTIME_DIR/harw/session.sock`. Interactive pinned node attachments
//! use the fullscreen ChatApp. Unix sockets and pipelines retain line attach.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_infra_client::KeyRef;
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, LocalNode, NodeIdentity, NodeVerifier, SignFuture, SignerError,
    TranscriptWrappedVerifier,
};
use harw_protocol::SessionPort;
use harw_session_remote::alias::{AliasStore, HostAlias, validate_record};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, NodeEndpoint, RemotePort, connect_pinned_direct,
    connect_unix,
};
use harw_tui::attach::{resolve_session, run_attach};
use harw_types::{IngressSurface, NodeId};

use crate::cli::AttachArgs;

pub(crate) mod hosted;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod join;

/// Dial options of the line client. `RemotePort` answers `hello` with the
/// dial-time grant, so the attachment features are requested here.
fn line_options() -> ConnectOptions {
    use harw_protocol::session_wire::features;
    let mut options = ConnectOptions::new("harw attach").with_background_results();
    options.features.extend(
        [
            features::SESSION_FILES_V1,
            features::IMAGES,
            features::STAGED_IMAGES_V1,
            features::MEDIA,
        ]
        .map(str::to_owned),
    );
    options
}

const MANAGED_ROLE_DIRECTORY: &str = "onion-rollover-clients";

#[cfg(all(unix, not(all(target_os = "linux", feature = "onion"))))]
fn managed_role_file_name(alias: &str) -> String {
    let digest = harw_protocol::onion_rollover::digest(alias.as_bytes());
    format!("{}.json", blake3::Hash::from_bytes(digest))
}

/// Relativer Pfad des Standard-Sockets unterhalb von `$XDG_RUNTIME_DIR`.
///
/// Platzhalter, bis die Konvention des Session-Daemons (#91) auf dieser Basis
/// liegt; dann dort statt hier ableiten.
const DEFAULT_SOCKET_REL: &str = "harw/session.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeRoute {
    OnionOnly,
    DirectOptIn,
}

/// Wohin verbunden wird.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// Lokaler AF_UNIX-Socket.
    Unix(PathBuf),
    /// Own-Cloud-Knoten (Node-Transport) laut Alias.
    Node {
        alias: String,
        endpoint: String,
        expected_node: String,
        route: NodeRoute,
    },
}

/// Standard-Socket aus dem Laufzeitverzeichnis.
///
/// # Errors
/// Ohne `XDG_RUNTIME_DIR` gibt es keinen sicheren Standardort; der Fehler
/// verweist auf `--socket`.
pub(crate) fn default_socket(xdg_runtime_dir: Option<&str>) -> Result<PathBuf, String> {
    match xdg_runtime_dir.filter(|dir| !dir.is_empty()) {
        Some(dir) => Ok(Path::new(dir).join(DEFAULT_SOCKET_REL)),
        None => Err(
            "kein Standard-Socket: XDG_RUNTIME_DIR ist nicht gesetzt; `--socket PATH` angeben"
                .to_owned(),
        ),
    }
}

/// Verzeichnis des maschinenlokalen Zustands (`HARW_STATE_DIR`, sonst XDG).
pub(crate) fn state_dir(
    harw_state_dir: Option<&str>,
    xdg_state_home: Option<&str>,
    home: Option<&str>,
) -> Result<PathBuf, String> {
    fn set(value: Option<&str>) -> Option<&str> {
        value.filter(|s| !s.is_empty())
    }
    if let Some(dir) = set(harw_state_dir) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(dir) = set(xdg_state_home) {
        return Ok(Path::new(dir).join("harw"));
    }
    if let Some(home) = set(home) {
        return Ok(Path::new(home).join(".local/state/harw"));
    }
    Err("kein Zustandsverzeichnis: HARW_STATE_DIR, XDG_STATE_HOME und HOME fehlen".to_owned())
}

/// Resolve an alias without losing the authenticated node identity.
pub(crate) fn target_from_record(record: &HostAlias) -> Result<Target, String> {
    validate_record(record).map_err(|e| format!("Host-Alias `{}`: {e}", record.alias))?;
    if let Some(path) = record.endpoint.strip_prefix("unix:") {
        return Ok(Target::Unix(PathBuf::from(path)));
    }
    let (endpoint, route) = if let Some(endpoint) = record.endpoint.strip_prefix("node-direct:") {
        if is_onion_endpoint(endpoint) {
            return Err(
                "Für Onion-Adressen ist `node:`, nicht `node-direct:` erforderlich.".into(),
            );
        }
        (endpoint, NodeRoute::DirectOptIn)
    } else {
        let endpoint = record
            .endpoint
            .strip_prefix("node:")
            .ok_or_else(|| "invalid node endpoint".to_owned())?;
        if !is_onion_endpoint(endpoint) {
            return Err("Direkte Verbindungen sind für diesen Alias aus. Verwende einen .onion-Locator oder konfiguriere bewusst `node-direct:`.".into());
        }
        (endpoint, NodeRoute::OnionOnly)
    };
    let expected_node = record
        .expected_node
        .clone()
        .ok_or_else(|| "node identity pin missing".to_owned())?;
    Ok(Target::Node {
        alias: record.alias.clone(),
        endpoint: endpoint.to_owned(),
        expected_node,
        route,
    })
}

fn is_onion_endpoint(endpoint: &str) -> bool {
    endpoint.rsplit_once(':').is_some_and(|(host, _)| {
        host.trim_end_matches('.')
            .to_ascii_lowercase()
            .ends_with(".onion")
    })
}

impl Target {
    /// Report the selected transport without leaking endpoint or key material.
    pub(crate) const fn transport_name(&self) -> &'static str {
        match self {
            Self::Unix(_) => "unix",
            Self::Node { .. } => "authenticated_node",
        }
    }

    pub(crate) async fn connect(
        self,
        home_override: Option<PathBuf>,
        options: ConnectOptions,
    ) -> Result<RemotePort, String> {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Self::Node { alias, route, .. } = &self {
            let home = crate::home::resolve_home(home_override.clone())?;
            let profile = harw_home::active_profile_name(&home);
            let profile_dir =
                crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
            if hosted::rollover_present(&profile_dir, alias)? {
                if *route != NodeRoute::OnionOnly {
                    return Err("managed Onion rollover cannot select a direct route".into());
                }
                return hosted::PinnedSource::load(home, self)
                    .await?
                    .connect_port(options)
                    .await
                    .map_err(|error| error.to_string());
            }
        }
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        if let Self::Node { alias, .. } = &self {
            require_unmanaged_alias(&crate::home::resolve_home(home_override.clone())?, alias)?;
        }
        let connection = match self {
            Self::Unix(path) => connect_unix(path.clone(), options)
                .await
                .map_err(|e| format!("Verbindung zu {} fehlgeschlagen: {e}", path.display()))?,
            Self::Node {
                alias,
                endpoint,
                expected_node,
                route,
            } => {
                connect_node_target(
                    &alias,
                    &endpoint,
                    &expected_node,
                    route,
                    home_override,
                    options,
                )
                .await?
            }
        };
        Ok(RemotePort::new(connection))
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

pub(crate) fn alias_store() -> Result<AliasStore, String> {
    let dir = state_dir(
        env("HARW_STATE_DIR").as_deref(),
        env("XDG_STATE_HOME").as_deref(),
        env("HOME").as_deref(),
    )?;
    Ok(AliasStore::new(&dir))
}

pub(crate) fn resolve_alias(alias: &str) -> Result<Target, String> {
    let record = alias_store()?
        .get(alias)
        .map_err(|error| format!("Host-Alias `{alias}`: {error}"))?
        .ok_or_else(|| format!("Host-Alias `{alias}` ist unbekannt"))?;
    target_from_record(&record)
}

pub(crate) async fn load_node_identity_for_profile(
    home: &Path,
    profile: &str,
) -> Result<LocalNode, String> {
    load_node_identity(home, profile).await
}

pub(crate) fn resolve_target(args: &AttachArgs) -> Result<Target, String> {
    if args.in_process {
        return Err("Der lokale Prozess hat kein externes Attach-Ziel.".to_owned());
    }
    if let Some(socket) = &args.socket {
        return Ok(Target::Unix(socket.clone()));
    }
    if let Some(alias) = &args.host {
        return resolve_alias(alias);
    }
    default_socket(env("XDG_RUNTIME_DIR").as_deref()).map(Target::Unix)
}

#[cfg(all(
    target_os = "linux",
    feature = "onion",
    any(
        feature = "onion-terminal-client",
        feature = "onion-operator-command-client"
    )
))]
pub(crate) fn target_rollover_present(home: &Path, alias: &str) -> Result<bool, String> {
    let active = harw_home::active_profile_name(home);
    let state = crate::session_serve_remote::remote_state_dir_for_profile(home, &active)?;
    hosted::rollover_present(&state, alias)
}

#[cfg(all(
    target_os = "linux",
    feature = "onion",
    any(
        feature = "onion-terminal-client",
        feature = "onion-operator-command-client"
    )
))]
pub(crate) async fn target_rollover(
    home: &Path,
    target: Target,
    origin: Option<&hosted::PinnedSource>,
) -> Result<Option<Arc<hosted::PinnedSource>>, String> {
    let Target::Node { alias, .. } = &target else {
        return Ok(None);
    };
    if !target_rollover_present(home, alias)? {
        return Ok(None);
    }
    let source = match origin {
        Some(origin) => origin.for_target(target)?,
        None => hosted::PinnedSource::load(home.to_path_buf(), target).await?,
    };
    source.require_managed()?;
    Ok(Some(Arc::new(source)))
}

/// Keep dedicated tools without a managed route from silently dialing genesis.
pub(crate) fn require_unmanaged_alias(home: &Path, alias: &str) -> Result<(), String> {
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        let directory = crate::session_serve_remote::remote_state_dir(home)?;
        if hosted::rollover_present(&directory, alias)? {
            return Err("This action is unavailable on the enrolled managed Onion route".into());
        }
    }
    #[cfg(all(unix, not(all(target_os = "linux", feature = "onion"))))]
    {
        let directory =
            crate::session_serve_remote::remote_state_dir(home)?.join(MANAGED_ROLE_DIRECTORY);
        match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {
                match std::fs::symlink_metadata(directory.join(managed_role_file_name(alias))) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => {
                        return Err(
                            "This build cannot mount the enrolled managed Onion route".into()
                        );
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err("The managed Onion role directory is unavailable".into()),
        }
    }
    #[cfg(not(unix))]
    let _ = (home, alias);
    Ok(())
}

/// Führt `harw attach` aus.
///
/// # Errors
/// Deutscher Fehlertext: Auflösung, Verbindung oder Attach-Fehler.
pub fn run(args: &AttachArgs, home_override: Option<PathBuf>) -> Result<(), String> {
    if args.in_process {
        return hosted::in_process::run(args, home_override);
    }
    run_target(args, home_override, resolve_target(args)?)
}

/// Runs the existing client entry for the embedded Client process profile.
#[cfg(all(
    target_os = "linux",
    any(
        feature = "eop-client",
        feature = "eop-client-gateway",
        feature = "eop-dual-plane"
    )
))]
pub(crate) fn run_embedded_client(args: &AttachArgs, home: PathBuf) -> Result<(), String> {
    if args.host.is_none() {
        return Err(
            "embedded client requires an explicitly configured Onion host alias".to_owned(),
        );
    }
    let target = resolve_target(args)?;
    require_onion_client_target(&target)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async move {
        let visit = async move {
            let source = Arc::new(hosted::PinnedSource::load(home, target).await?);
            #[cfg(feature = "onion")]
            if args.rollover_preflight || args.rollover_recover.is_some() || args.rollover_fetch {
                return rollover_visit(args, &source).await;
            }
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                return harw_tui::hosted::run_hosted_attach(
                    source, args.session.clone(), harw_tui::TuiClientSources::default(),
                ).await.map_err(|error| error.to_string());
            }
            let options = line_options();
            let (port, reconnect) = source.open_line(options).await.map_err(|error| error.to_string())?;
            let session = match &args.session {
                Some(query) => Some(resolve_session(port.as_ref(), query).await.map_err(|error| error.to_string())?),
                None => None,
            };
            harw_tui::attach::run_attach_with_sources(
                port,
                session,
                Some(reconnect),
                #[cfg(feature = "onion-dod-client")]
                None,
                #[cfg(feature = "onion-operator-command-client")]
                None,
            ).await.map_err(|error| error.to_string())
        };
        tokio::select! {
            biased;
            () = crate::embedded_uia::profiled::withdrawn() => Err("embedded client grant withdrawn".into()),
            result = visit => result,
        }
    })
}

fn require_onion_client_target(target: &Target) -> Result<(), String> {
    if !matches!(
        target,
        Target::Node {
            route: NodeRoute::OnionOnly,
            ..
        }
    ) {
        return Err("embedded client requires a pinned Onion target".to_owned());
    }
    Ok(())
}

/// One explicit rollover visit of the pinned alias. It opens no session.
#[cfg(all(target_os = "linux", feature = "onion"))]
async fn rollover_visit(args: &AttachArgs, source: &hosted::PinnedSource) -> Result<(), String> {
    let status = match args.rollover_recover.as_deref() {
        Some(path) => source.rollover_recover(path).await,
        None if args.rollover_fetch => source.rollover_fetch().await,
        None => source.rollover_preflight().await,
    }
    .map_err(|error| error.to_string())?;
    println!(
        "Onion rollover {:?}, local active generation {}, local reserved high-water {}",
        status.phase,
        status.active_generation.get(),
        status.reserved_high_water.get(),
    );
    if let Some(progress) = status.progress {
        println!(
            "Required peers {}, durably staged {}, committed and confirmed {}",
            progress.required, progress.staged, progress.committed,
        );
    }
    if let Some(deadline) = status.drain_until_ms {
        println!("Signed drain deadline {deadline} ms since Unix epoch");
    }
    Ok(())
}

fn run_target(
    args: &AttachArgs,
    home_override: Option<PathBuf>,
    target: Target,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("Runtime konnte nicht gestartet werden: {e}"))?;
    runtime.block_on(async move {
        if args.rollover_preflight || args.rollover_recover.is_some() || args.rollover_fetch {
            require_onion_client_target(&target)?;
            #[cfg(all(target_os = "linux", feature = "onion"))]
            {
                let home = crate::home::resolve_home(home_override)?;
                let source = hosted::PinnedSource::load(home, target).await?;
                return rollover_visit(args, &source).await;
            }
            #[cfg(not(all(target_os = "linux", feature = "onion")))]
            return Err("this build has no managed Onion rollover client".to_owned());
        }
        if matches!(&target, Target::Node { .. })
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
        {
            let home = crate::home::resolve_home(home_override)?;
            let source = Arc::new(hosted::PinnedSource::load(home.clone(), target).await?);
            let sources = harw_tui::TuiClientSources::default();
            #[cfg(all(target_os = "linux", feature = "onion"))]
            let sources = sources.with_assistant(Arc::new(
                hosted::personal::AssistantSources::new(home.clone()),
            ));
            #[cfg(all(unix, feature = "onion-terminal-client"))]
            let sources = {
                let terminals = crate::terminal_cmd::WorkspaceSources::new(home.clone());
                #[cfg(all(target_os = "linux", feature = "onion"))]
                let terminals = terminals.with_hosted(source.clone());
                sources.with_terminals(Arc::new(terminals))
            };
            #[cfg(all(unix, feature = "onion-operator-command-client"))]
            let sources = {
                let commands = crate::operator_command_cmd::WorkspaceSources::new(home);
                #[cfg(all(target_os = "linux", feature = "onion"))]
                let commands = commands.with_hosted(source.clone());
                sources.with_operator_commands(Arc::new(commands))
            };
            return harw_tui::hosted::run_hosted_attach(source, args.session.clone(), sources)
                .await
                .map_err(|error| error.to_string());
        }
        let options = line_options();
        if matches!(&target, Target::Node { .. }) {
            let home = crate::home::resolve_home(home_override)?;
            #[cfg(all(target_os = "linux", feature = "onion"))]
            if let Target::Node { alias, .. } = &target {
                let profile = harw_home::active_profile_name(&home);
                let state =
                    crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
                if hosted::rollover_present(&state, alias)? {
                    require_onion_client_target(&target)?;
                }
            }
            let source = Arc::new(hosted::PinnedSource::load(home.clone(), target).await?);
            return run_line_attach(source, home, args.session.as_deref(), options).await;
        }
        #[cfg(all(unix, feature = "onion-operator-command-client"))]
        let command_home = crate::home::resolve_home(home_override.clone()).ok();
        let port: Arc<dyn SessionPort> = Arc::new(target.connect(home_override, options).await?);
        let session = match &args.session {
            Some(query) => Some(
                resolve_session(port.as_ref(), query)
                    .await
                    .map_err(|e| e.to_string())?,
            ),
            None => None,
        };
        #[cfg(all(unix, feature = "onion-operator-command-client"))]
        if let Some(home) = command_home {
            let sources = Arc::new(crate::operator_command_cmd::WorkspaceSources::new(home));
            return harw_tui::attach::run_attach_with_commands(port, session, sources)
                .await
                .map_err(|error| error.to_string());
        }
        run_attach(port, session).await.map_err(|e| e.to_string())
    })
}

/// Attaches the line client to a pinned node and keeps it attached across
/// planned connection renewals and signed route changes.
async fn run_line_attach(
    source: Arc<hosted::PinnedSource>,
    home: PathBuf,
    query: Option<&str>,
    options: ConnectOptions,
) -> Result<(), String> {
    let (port, reconnect) = source
        .open_line(options)
        .await
        .map_err(|error| error.to_string())?;
    let session = match query {
        Some(query) => Some(
            resolve_session(port.as_ref(), query)
                .await
                .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    #[cfg(all(unix, feature = "onion-operator-command-client"))]
    let commands = {
        let commands = crate::operator_command_cmd::WorkspaceSources::new(home);
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let commands = commands.with_hosted(source.clone());
        Arc::new(commands)
    };
    #[cfg(not(all(unix, feature = "onion-operator-command-client")))]
    let _ = home;
    harw_tui::attach::run_attach_with_sources(
        port,
        session,
        Some(reconnect),
        #[cfg(feature = "onion-dod-client")]
        None, // The interactive hosted view owns DoD terminal input.
        #[cfg(all(unix, feature = "onion-operator-command-client"))]
        Some(commands),
    )
    .await
    .map_err(|error| error.to_string())
}

pub(crate) fn load_node_config(
    home: &Path,
    profile: &str,
    cwd: &Path,
) -> Result<harw_config::ResolvedConfig, String> {
    let spec = crate::runtime_entry::runtime_spec(
        harw_runtime::EntryKind::SessionHost,
        home,
        cwd,
        crate::runtime_entry::local_principal(IngressSurface::Tui),
    );
    harw_runtime::load_config_for_profile(&spec, profile)
        .map(|(config, _)| config)
        .map_err(|e| format!("Konfiguration: {e}"))
}

/// Build a node client from the selected home and its trusted peer registry.
async fn connect_node_target(
    alias: &str,
    endpoint: &str,
    expected_node: &str,
    route: NodeRoute,
    home_override: Option<PathBuf>,
    options: ConnectOptions,
) -> Result<harw_session_remote::RemoteConnection, String> {
    if route == NodeRoute::OnionOnly
        && !cfg!(any(
            feature = "onion",
            feature = "eop-client",
            all(unix, feature = "onion-operator-command-client")
        ))
    {
        return Err(format!(
            "Host-Alias `{alias}`: dieses harw enthält keinen Tor-Client; kein Direktrückfall"
        ));
    }
    let home = crate::home::resolve_home(home_override)?;
    let profile_name = harw_home::active_profile_name(&home);
    let profile = crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile_name)?;
    let text = crate::session_serve_remote::read_peer_pins(
        &profile.join(crate::session_listener::PEERS_FILE),
    )?;
    let (peers, _) = crate::session_listener::parse_peers(&text);
    let node = NodeId::try_from_str(expected_node)
        .map_err(|e| format!("Host-Alias `{alias}` node id: {e}"))?;
    if !peers.is_known(&node) {
        return Err(format!(
            "Host-Alias `{alias}`: Knotenschlüssel im aktiven Profil fehlt"
        ));
    }
    let local = load_node_identity(&home, &profile_name).await?;
    let verifier = TranscriptWrappedVerifier::new(peers);
    match route {
        NodeRoute::DirectOptIn => {
            connect_authenticated_node(alias, endpoint, expected_node, &local, &verifier, options)
                .await
        }
        #[cfg(any(
            feature = "onion",
            feature = "eop-client",
            all(unix, feature = "onion-operator-command-client")
        ))]
        NodeRoute::OnionOnly => {
            use harw_session_remote::{OnionClientConfig, OnionConnector, OnionLocator};

            let locator = endpoint
                .parse::<OnionLocator>()
                .map_err(|_| format!("Host-Alias `{alias}`: ungültiger v3-.onion-Locator"))?;
            let tor_root = profile.join("attach-tor-client");
            let state = tor_root.join("state");
            let cache = tor_root.join("cache");
            for path in [&tor_root, &state, &cache] {
                crate::session_serve::private_dir(path)?;
            }
            let connector = OnionConnector::launch(
                local,
                Arc::new(verifier),
                &OnionClientConfig::new(state, cache),
            )
            .map_err(|error| format!("Host-Alias `{alias}`: {error}"))?;
            connector
                .connect_pinned(&locator, &node, options, &ConnectCancellation::new())
                .await
                .map_err(|error| format!("Host-Alias `{alias}`: {error}"))
        }
        #[cfg(not(any(
            feature = "onion",
            feature = "eop-client",
            all(unix, feature = "onion-operator-command-client")
        )))]
        NodeRoute::OnionOnly => Err(format!(
            "Host-Alias `{alias}`: dieses harw enthält keinen Tor-Client"
        )),
    }
}

/// The trusted profile's current node identity and local AuthHub selection.
#[derive(Clone)]
pub(crate) struct NodeCustodyConfig {
    pub(crate) node: NodeId,
    /// Name of the node key in the AuthHub. It is the node ID itself, unless
    /// `harw device join` created the key before the node ID was known.
    key_id: String,
    /// Minimum transport class the operator requires for outgoing connections.
    pub(crate) required_transport: Option<harw_node_transport::TransportClass>,
    infrastructure: harw_config::InfrastructureSection,
}

impl NodeCustodyConfig {
    pub(crate) fn load(home: &Path, profile: &str) -> Result<Self, String> {
        let cwd = std::env::current_dir().map_err(|e| format!("Arbeitsverzeichnis: {e}"))?;
        let config = load_node_config(home, profile, &cwd)?;
        // A configured node always wins over the record of a joined client.
        let (node, key_id) = match config.harness.session_listener.node_id.as_deref() {
            Some(id) => {
                let node = NodeId::try_from_str(id).map_err(|e| format!("lokale node_id: {e}"))?;
                let key_id = node.as_str().to_owned();
                (node, key_id)
            }
            None => joined_identity(home, profile)?.ok_or_else(|| {
                "[session_listener] node_id fehlt für den lokalen Client".to_owned()
            })?,
        };
        let required_transport = config
            .harness
            .session_listener
            .required_client_transport
            .map(crate::session_listener::transport_class);
        let infrastructure = config
            .infrastructure
            .ok_or_else(|| "[infrastructure] AuthHub fehlt".to_owned())?;
        Ok(Self {
            node,
            key_id,
            required_transport,
            infrastructure,
        })
    }

    /// Name under which the AuthHub signs for this node.
    pub(crate) fn key_id(&self) -> &str {
        &self.key_id
    }

    pub(crate) fn same_custody(&self, other: &Self) -> bool {
        self.node == other.node
            && self.key_id == other.key_id
            && self.required_transport == other.required_transport
            && self.infrastructure.auth_socket == other.infrastructure.auth_socket
            && self.infrastructure.token_file == other.infrastructure.token_file
    }

    pub(crate) fn authhub(&self) -> Result<harw_infra_client::AuthHubClient, String> {
        crate::secret_store::authhub_client(&self.infrastructure)
    }

    pub(crate) async fn public_key(
        &self,
        client: &harw_infra_client::AuthHubClient,
    ) -> Result<Vec<u8>, String> {
        let key = KeyRef::latest(
            crate::session_listener::NODE_IDENTITY_NAMESPACE,
            self.key_id(),
        )
        .map_err(|e| format!("node identity key: {e}"))?;
        client
            .public_key(&key)
            .await
            .map(harw_infra_client::PublicKeyBytes::into_vec)
            .map_err(|_| "AuthHub node identity public key nicht lesbar".to_owned())
    }
}

/// The node that `harw device join` recorded for this profile, with the name
/// of its key.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn joined_identity(home: &Path, profile: &str) -> Result<Option<(NodeId, String)>, String> {
    join::identity(home, profile)
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
fn joined_identity(_home: &Path, _profile: &str) -> Result<Option<(NodeId, String)>, String> {
    Ok(None)
}

/// Signs for exactly one node with the key that the AuthHub holds for it.
pub(crate) struct KeyedSign {
    hub: crate::session_listener::HubSign,
    node: String,
    key_id: String,
}

impl AuthHubSign for KeyedSign {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        key_id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        // The signer asks by node ID. Any other name is not this node.
        if key_id != self.node {
            return Box::pin(async { Err(SignerError::new("foreign node signing key refused")) });
        }
        self.hub.sign_with_key(namespace, &self.key_id, message)
    }
}

/// Use the AuthHub credential of the profile selected for this connection.
pub(crate) async fn load_enrolled_node_custody(
    home: &Path,
    profile: &str,
) -> Result<
    (
        NodeId,
        Vec<u8>,
        Arc<KeyedSign>,
        Option<harw_node_transport::TransportClass>,
    ),
    String,
> {
    let custody = NodeCustodyConfig::load(home, profile)?;
    let client = custody.authhub()?;
    let public_key = custody.public_key(&client).await?;
    let signer = KeyedSign {
        hub: crate::session_listener::HubSign(client),
        node: custody.node.as_str().to_owned(),
        key_id: custody.key_id,
    };
    Ok((
        custody.node,
        public_key,
        Arc::new(signer),
        custody.required_transport,
    ))
}

pub(crate) async fn load_node_identity(home: &Path, profile: &str) -> Result<LocalNode, String> {
    let (node, public_key, custody, required) = load_enrolled_node_custody(home, profile).await?;
    let key_ref = format!("harw.node-identity/{}", custody.key_id);
    let signer = AuthHubNodeSigner::new(custody, &node)
        .and_then(|signer| signer.with_self_check(public_key.clone()))
        .map_err(|e| format!("node signer: {e}"))?;
    Ok(LocalNode::new(
        NodeIdentity {
            node_id: node.clone(),
            public_key,
            key_ref,
        },
        Arc::new(signer),
    )
    .with_required_transport(required))
}

/// Load a separately provisioned AuthHub agent key from trusted profile
/// configuration and verify the exact public key expected by the target.
#[cfg(all(unix, feature = "onion-agent-tools-client"))]
pub(crate) async fn load_agent_identity_for_profile(
    home: &Path,
    profile: &str,
    node: NodeId,
    fingerprint: [u8; 32],
) -> Result<LocalNode, String> {
    let config = load_node_config(home, profile, home)?;
    if config.harness.session_listener.node_id.as_deref() == Some(node.as_str()) {
        return Err("Der Agentenzugang benötigt einen eigenen AuthHub-Knoten".into());
    }
    let infrastructure = config
        .infrastructure
        .as_ref()
        .ok_or_else(|| "[infrastructure] AuthHub fehlt".to_owned())?;
    let required = config
        .harness
        .session_listener
        .required_client_transport
        .map(crate::session_listener::transport_class);
    authhub_node_identity(infrastructure, node, Some(fingerprint))
        .await
        .map(|local| local.with_required_transport(required))
}

async fn authhub_node_identity(
    infrastructure: &harw_config::infrastructure_toml::InfrastructureSection,
    node: NodeId,
    fingerprint: Option<[u8; 32]>,
) -> Result<LocalNode, String> {
    let client = crate::secret_store::authhub_client(infrastructure)?;
    let key = KeyRef::latest("harw.node-identity", node.as_str())
        .map_err(|e| format!("node identity key: {e}"))?;
    let public_key = client
        .public_key(&key)
        .await
        .map_err(|_| "AuthHub node identity public key nicht lesbar".to_owned())?
        .into_vec();
    if fingerprint.is_some_and(|expected| {
        harw_node_transport::node_key_fingerprint(&public_key) != Some(expected)
    }) {
        return Err("Der AuthHub-Agentenschlüssel stimmt nicht mit dem Profil überein".into());
    }
    let signer = AuthHubNodeSigner::new(Arc::new(crate::session_listener::HubSign(client)), &node)
        .and_then(|signer| signer.with_self_check(public_key.clone()))
        .map_err(|e| format!("node signer: {e}"))?;
    Ok(LocalNode::new(
        NodeIdentity {
            node_id: node.clone(),
            public_key,
            key_ref: format!("harw.node-identity/{}", node.as_str()),
        },
        Arc::new(signer),
    ))
}

#[cfg(feature = "onion")]
pub(crate) async fn fenced_owner_status(
    owner: Target,
    hub: Target,
    home_override: Option<PathBuf>,
    session: harw_types::SessionId,
) -> Result<harw_protocol::session_wire::OwnerObservationStatus, String> {
    use harw_node_transport::{ClientOptions, PinnedPeers, node_key_fingerprint};
    use harw_onion::{OnionClient, OnionClientConfig, OnionLocator};
    use harw_session_remote::OwnerStatusDevice;
    use std::time::Duration;

    fn target(target: Target, home: &Path) -> Result<(OnionLocator, NodeId), String> {
        let Target::Node {
            alias,
            endpoint,
            expected_node,
            route: NodeRoute::OnionOnly,
        } = target
        else {
            return Err(
                "Fenced owner status requires two pinned Onion aliases; no direct fallback".into(),
            );
        };
        require_unmanaged_alias(home, &alias)?;
        let locator = endpoint
            .parse::<OnionLocator>()
            .map_err(|_| "Invalid pinned v3 Onion locator")?;
        let node =
            NodeId::try_from_str(expected_node).map_err(|_| "Invalid pinned node identity")?;
        Ok((locator, node))
    }

    fn exact_pin(text: &str, expected: &NodeId) -> Option<Vec<u8>> {
        let mut matches = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('|'))
            .filter(|(node, _)| node.trim() == expected.as_str());
        let (_, hex) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        crate::session_listener::decode_hex(hex.trim())
    }

    let home = crate::home::resolve_home(home_override)?;
    let (owner_locator, owner_node) = target(owner, &home)?;
    let (hub_locator, hub_node) = target(hub, &home)?;
    if owner_node == hub_node || owner_locator.host() == hub_locator.host() {
        return Err(
            "Fenced owner status requires distinct owner and Hub identities and Onion services"
                .into(),
        );
    }

    let profile_name = harw_home::active_profile_name(&home);
    let profile = crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile_name)?;
    let pins = crate::session_serve_remote::read_private_peer_pins(&profile)
        .map_err(|_| "Fenced owner status: profile peer pins unavailable or ambiguous")?;
    let local = load_node_identity(&home, &profile_name)
        .await
        .map_err(|_| "Fenced owner status: active enrolled profile identity unavailable")?;
    let owner_key = exact_pin(&pins, &owner_node)
        .ok_or("Fenced owner status: owner key is not pinned in this profile")?;
    let hub_key = exact_pin(&pins, &hub_node)
        .ok_or("Fenced owner status: Hub key is not pinned in this profile")?;
    if &owner_node == local.node_id()
        || &hub_node == local.node_id()
        || owner_key == hub_key
        || owner_key == local.identity.public_key
        || hub_key == local.identity.public_key
        || node_key_fingerprint(&owner_key).is_none()
        || node_key_fingerprint(&hub_key).is_none()
    {
        return Err(
            "Fenced owner status: device, owner and Hub must have distinct valid node keys".into(),
        );
    }
    let mut owner_pins = PinnedPeers::new();
    owner_pins
        .pin(owner_node.clone(), owner_key)
        .map_err(|_| "Fenced owner status: invalid owner key pin")?;
    let mut hub_pins = PinnedPeers::new();
    hub_pins
        .pin(hub_node.clone(), hub_key)
        .map_err(|_| "Fenced owner status: invalid Hub key pin")?;
    let owner_verifier = TranscriptWrappedVerifier::new(owner_pins);
    let hub_verifier = TranscriptWrappedVerifier::new(hub_pins);
    let device = OwnerStatusDevice::from_enrolled_node(&local)
        .map_err(|_| "Fenced owner status: invalid active device key")?;

    let ensure_same_profile = || -> Result<(), String> {
        let current = crate::session_serve_remote::remote_state_dir(&home)?;
        if current != profile
            || !crate::session_serve_remote::read_private_peer_pins(&profile)
                .is_ok_and(|current| current == pins)
        {
            return Err(
                "Fenced owner status: profile or peer pins changed during the operation".into(),
            );
        }
        Ok(())
    };
    ensure_same_profile()?;

    let tor_root = profile.join("attach-tor-client");
    let state = tor_root.join("state");
    let cache = tor_root.join("cache");
    for path in [&tor_root, &state, &cache] {
        crate::session_serve::private_dir(path)?;
    }
    let client = OnionClient::launch(&OnionClientConfig::new(state, cache))
        .map_err(|_| "Fenced owner status: Onion client unavailable")?;
    let timeout = Duration::from_secs(120);
    let dial_error =
        |_| "Fenced owner status: a pinned Onion link could not be reached. No fallback.";
    let auth_error =
        |_| "Fenced owner status: a pinned peer could not be authenticated or refused Observe";
    let transport = ClientOptions {
        handshake_timeout: Duration::from_secs(30),
        ..ClientOptions::default()
    };
    let mut options = ConnectOptions::new("harw gateway control fenced-owner-status");
    options.limits.hello_timeout = options.limits.hello_timeout.max(Duration::from_secs(60));
    let (mut owner_link, mut hub_link) = tokio::try_join!(
        async {
            let io = client
                .dial_owner_status(&owner_locator, timeout)
                .await
                .map_err(dial_error)?;
            device
                .connect_owner_over(io, &owner_node, &owner_verifier, options, &transport)
                .await
                .map_err(auth_error)
        },
        async {
            let io = client
                .dial_owner_status(&hub_locator, timeout)
                .await
                .map_err(dial_error)?;
            device
                .connect_hub_over(io, &hub_node, &hub_verifier, &transport)
                .await
                .map_err(auth_error)
        },
    )?;
    ensure_same_profile()?;
    hub_link.require_live().map_err(auth_error)?;

    // Arm both authenticated Onion links before starting the short owner
    // reservation. Never auto-repeat an ambiguous reservation or fall back to V1.
    let status = owner_link
        .reserve(session)
        .await
        .map_err(|_| "Fenced owner status: owner reservation unavailable")?
        .read(&mut hub_link)
        .await
        .map_err(|_| "Fenced owner status: the owner and Hub did not confirm the status")?;
    ensure_same_profile()?;
    drop((owner_link, hub_link, client));
    Ok(status)
}

pub(crate) async fn connect_authenticated_node(
    alias: &str,
    endpoint: &str,
    expected_node: &str,
    local: &LocalNode,
    verifier: &dyn NodeVerifier,
    options: ConnectOptions,
) -> Result<harw_session_remote::RemoteConnection, String> {
    if is_onion_endpoint(endpoint) {
        return Err("Onion-Locators are never forwarded to direct TCP or DNS.".into());
    }
    let expected_node = NodeId::try_from_str(expected_node)
        .map_err(|e| format!("Host-Alias `{alias}` node id: {e}"))?;
    if !verifier.is_known(&expected_node) {
        return Err(format!(
            "Host-Alias `{alias}`: Knotenschlüssel im aktiven Profil fehlt"
        ));
    }
    // Existing node-direct aliases still allow hostnames. Public v1 profiles
    // are IP-only, and Onion aliases never reach this resolver.
    let addr = tokio::net::lookup_host(endpoint)
        .await
        .map_err(|e| format!("Host-Alias `{alias}`: {e}"))?
        .next()
        .ok_or_else(|| format!("Host-Alias `{alias}`: keine Adresse"))?;
    connect_pinned_direct(
        NodeEndpoint {
            addr,
            expected_node,
        },
        local,
        verifier,
        options,
        &ConnectCancellation::new(),
    )
    .await
    .map_err(|e| format!("Verbindung zu Host-Alias `{alias}` fehlgeschlagen: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_client_refuses_unix_and_explicit_direct_aliases() {
        let unix = Target::Unix(PathBuf::from("/run/unused.sock"));
        assert!(require_onion_client_target(&unix).is_err());
        let target = |route| Target::Node {
            alias: "test".to_owned(),
            endpoint: "not-dialed".to_owned(),
            expected_node: "fixture".to_owned(),
            route,
        };
        assert!(require_onion_client_target(&target(NodeRoute::DirectOptIn)).is_err());
        assert!(require_onion_client_target(&target(NodeRoute::OnionOnly)).is_ok());
    }

    fn args(socket: Option<&str>, host: Option<&str>) -> AttachArgs {
        AttachArgs {
            in_process: false,
            rollover_preflight: false,
            rollover_recover: None,
            rollover_fetch: false,
            session: None,
            socket: socket.map(PathBuf::from),
            host: host.map(str::to_owned),
        }
    }

    #[test]
    fn a_rollover_fetch_needs_one_host_and_no_other_mode() {
        use crate::cli::{Cli, Command};
        use clap::Parser as _;

        let parse = |options: &[&str]| {
            Cli::try_parse_from(["harw", "attach"].iter().chain(options).copied())
                .map(|cli| cli.command)
        };
        let fetch = ["--host", "h", "--rollover-fetch"];
        assert!(matches!(
            parse(&fetch),
            Ok(Some(Command::Attach(args)))
                if args.rollover_fetch
                    && !args.rollover_preflight
                    && args.rollover_recover.is_none()
                    && args.host.as_deref() == Some("h")
        ));
        assert!(matches!(
            parse(&fetch[..2]),
            Ok(Some(Command::Attach(args))) if !args.rollover_fetch
        ));
        assert!(parse(&["--rollover-fetch"]).is_err());
        assert!(parse(&["--in-process", "--rollover-fetch"]).is_err());
        for other in [
            &["session"][..],
            &["--rollover-preflight"],
            &["--rollover-recover", "f"],
            &["--in-process"],
        ] {
            assert!(parse(&[&fetch[..], other].concat()).is_err());
        }
    }

    #[test]
    fn explicit_socket_wins() {
        assert_eq!(
            resolve_target(&args(Some("/tmp/x.sock"), None)),
            Ok(Target::Unix(PathBuf::from("/tmp/x.sock")))
        );
    }

    #[test]
    fn default_socket_needs_runtime_dir() {
        assert_eq!(
            default_socket(Some("/run/user/1")),
            Ok(PathBuf::from("/run/user/1/harw/session.sock"))
        );
        assert!(default_socket(None).is_err_and(|m| m.contains("--socket")));
        assert!(default_socket(Some("")).is_err());
    }

    #[test]
    fn state_dir_precedence() {
        assert_eq!(
            state_dir(Some("/s"), Some("/x"), Some("/h")),
            Ok(PathBuf::from("/s"))
        );
        assert_eq!(
            state_dir(None, Some("/x"), Some("/h")),
            Ok(PathBuf::from("/x/harw"))
        );
        assert_eq!(
            state_dir(None, None, Some("/h")),
            Ok(PathBuf::from("/h/.local/state/harw"))
        );
        assert!(state_dir(None, None, None).is_err());
    }

    #[test]
    fn node_identity_and_authhub_come_from_selected_home_not_untrusted_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        std::fs::write(
            home.path().join("config.toml"),
            "[session_listener]\nnode_id = \"trusted-client\"\n[infrastructure]\nauth_socket = \"/trusted/auth.sock\"\n",
        )?;
        let project_config = project.path().join(".harw");
        std::fs::create_dir(&project_config)?;
        std::fs::write(
            project_config.join("config.toml"),
            "[session_listener]\nnode_id = \"attacker\"\n[infrastructure]\nauth_socket = \"/attacker/auth.sock\"\n",
        )?;
        let config = load_node_config(home.path(), "default", project.path())?;
        assert_eq!(
            config.harness.session_listener.node_id.as_deref(),
            Some("trusted-client")
        );
        assert_eq!(
            config.infrastructure.and_then(|i| i.auth_socket),
            Some(PathBuf::from("/trusted/auth.sock"))
        );
        Ok(())
    }

    #[test]
    fn a_changed_key_name_is_another_custody() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        std::fs::write(
            home.path().join("config.toml"),
            "[session_listener]\nnode_id = \"configured\"\n[infrastructure]\nauth_socket = \"/trusted/auth.sock\"\n",
        )?;
        let custody = NodeCustodyConfig::load(home.path(), "default")?;
        assert_eq!(custody.key_id(), "configured");
        assert!(custody.same_custody(&custody.clone()));
        let mut other = custody.clone();
        other.key_id = "client-other".to_owned();
        assert!(!custody.same_custody(&other));
        Ok(())
    }

    #[tokio::test]
    async fn a_node_signer_refuses_the_name_of_another_node()
    -> Result<(), Box<dyn std::error::Error>> {
        // The socket does not exist, so a request to the hub fails differently.
        let hub = crate::secret_store::authhub_client(&harw_config::InfrastructureSection {
            auth_socket: Some(PathBuf::from("/nonexistent/harw-auth-test.sock")),
            ..Default::default()
        })?;
        let signer = KeyedSign {
            hub: crate::session_listener::HubSign(hub),
            node: "phone-own".to_owned(),
            key_id: "client-own".to_owned(),
        };
        let namespace = crate::session_listener::NODE_IDENTITY_NAMESPACE;
        for foreign in ["client-own", "gateway"] {
            let error = signer
                .sign_with_key(namespace, foreign, Vec::new())
                .await
                .err()
                .ok_or("a foreign name must not sign")?;
            assert!(error.to_string().contains("foreign"), "{error}");
        }
        let error = signer
            .sign_with_key(namespace, "phone-own", Vec::new())
            .await
            .err()
            .ok_or("no hub is running")?;
        assert!(!error.to_string().contains("foreign"), "{error}");
        Ok(())
    }

    #[tokio::test]
    async fn node_identity_keeps_the_selected_profile_across_an_active_profile_switch()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let home = tempfile::tempdir()?;
        std::fs::write(
            home.path().join("config.toml"),
            "[session_listener]\nnode_id = \"test-device\"\n",
        )?;
        let active = harw_home::active_profile_path(home.path());
        let make_profile = |name| -> Result<UnixListener, Box<dyn std::error::Error>> {
            let dir = harw_home::profile_dir(home.path(), name)?;
            std::fs::create_dir_all(&dir)?;
            let socket = dir.join("auth.sock");
            let config = format!("[infrastructure]\nauth_socket = \"{}\"\n", socket.display(),);
            std::fs::write(dir.join("config.toml"), config)?;
            Ok(UnixListener::bind(socket)?)
        };
        let a = make_profile("profile-a")?;
        let b = make_profile("profile-b")?;
        std::fs::write(&active, "profile-a")?;
        let selected = harw_home::active_profile_name(home.path());
        assert_eq!(selected, "profile-a");
        let loading = load_node_identity(home.path(), &selected);
        // Switch after selecting the profile and before polling the identity load.
        std::fs::write(&active, "profile-b")?;

        let reply = async {
            let (socket, profile) = tokio::select! {
                result = a.accept() => (result?.0, "profile-a"),
                result = b.accept() => (result?.0, "profile-b"),
            };
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await?;
            assert!(request.starts_with("GET /v1/keys/harw.node-identity/test-device/public "));
            while !request.is_empty() && request != "\r\n" {
                request.clear();
                socket.read_line(&mut request).await?;
            }
            // Restore A while its selected AuthHub lookup is still in flight.
            std::fs::write(&active, "profile-a")?;
            let key_byte = if profile == "profile-a" { 1 } else { 2 };
            let key = [key_byte; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\n\r\n",
                key.len(),
            );
            socket.write_all(response.as_bytes()).await?;
            socket.write_all(&key).await?;
            Ok::<_, std::io::Error>(profile)
        };
        let (local, socket) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::try_join!(
                async { loading.await.map_err(std::io::Error::other) },
                reply
            )
        })
        .await??;
        assert_eq!(socket, "profile-a");
        assert_eq!(local.node_id().as_str(), "test-device");
        assert_eq!(
            local.identity.public_key,
            [1; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN]
        );
        Ok(())
    }

    #[cfg(all(
        unix,
        feature = "onion-operator-command-client",
        not(any(feature = "onion", feature = "eop-client"))
    ))]
    #[tokio::test]
    async fn operator_command_client_reaches_the_onion_attach_pin_gate()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let error = connect_node_target(
            "lab",
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443",
            "lab-node",
            NodeRoute::OnionOnly,
            Some(home.path().to_path_buf()),
            ConnectOptions::new("test"),
        )
        .await
        .err()
        .ok_or("Onion attach must require enrolled pins")?;
        assert!(error.contains("remote peer pins unavailable"), "{error}");
        Ok(())
    }

    #[test]
    fn unix_alias_and_invalid_endpoint_are_validated() {
        let record = HostAlias {
            alias: "local".to_owned(),
            endpoint: "unix:/run/harw.sock".to_owned(),
            expected_node: None,
        };
        assert_eq!(
            target_from_record(&record),
            Ok(Target::Unix(PathBuf::from("/run/harw.sock")))
        );
        let mut invalid = record;
        invalid.endpoint = "ftp://x".to_owned();
        assert!(target_from_record(&invalid).is_err());
        invalid.endpoint = "unix:".to_owned();
        assert!(target_from_record(&invalid).is_err());
    }

    #[test]
    fn node_alias_retains_required_identity_pin() {
        let record = harw_session_remote::alias::HostAlias {
            alias: "lab".to_owned(),
            endpoint: "node-direct:127.0.0.1:7443".to_owned(),
            expected_node: Some("gateway-a".to_owned()),
        };
        assert_eq!(
            target_from_record(&record),
            Ok(Target::Node {
                alias: "lab".to_owned(),
                endpoint: "127.0.0.1:7443".to_owned(),
                expected_node: "gateway-a".to_owned(),
                route: NodeRoute::DirectOptIn,
            })
        );
        let mut missing = record;
        missing.expected_node = None;
        assert!(target_from_record(&missing).is_err());
    }

    #[test]
    fn unreachable_socket_is_an_error_not_a_panic() {
        let result = run(
            &args(Some("/nonexistent/harw-attach-test.sock"), None),
            None,
        );
        assert!(result.is_err());
    }
}
