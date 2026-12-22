//! The signed recovery history of every Client recipient: its private export,
//! the QR sequence for a scan in person, and a separate read-only Onion
//! service for devices that missed a planned address change. Nothing here
//! signs, and every recipient still checks the history against its own pin.

use std::ffi::OsStr;
use std::io::{IsTerminal as _, Read as _};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, read_dir_names, write_atomic_at_with_outcome,
};
use harw_infra_client::{AuthHubClient, BearerToken, ClientOptions, KeyRef};
use harw_node_transport::{
    AuthHubNodeSigner, LocalNode, NodeBody, NodeIdentity, NodeTransportServer,
    OwnerProcessChannelBinding, PinnedPeers, ServerOptions, TranscriptWrappedVerifier, empty_body,
    full_body, node_key_fingerprint, owner_process_channel_binding_of,
};
use harw_onion::{
    AcceptedOnionStream, DEFAULT_VIRTUAL_PORT, OnionError, OnionLocator, OnionPublisherStatus,
    OnionServer, OnionServerConfig, OnionSupervisor,
};
use harw_protocol::onion_rollover::{
    Digest, HandoverState, RECOVERY_PATH, RolloverPlane, RouteScope, digest, recovery_frames,
    recovery_scope,
};
use harw_session_remote::ConnectionProfile;
use harw_session_remote::rollover::{MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle};
use harw_types::NodeId;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use qrcode::render::unicode::Dense1x2;
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;

use super::{PrivateDirectory, Result, recipient_label, store::View};
use crate::session_listener::{
    HubSign, NODE_IDENTITY_NAMESPACE, decode_hex, parse_peers, peer_key_fingerprints,
};

const FILE_PREFIX: &str = "client-recovery-";
const FILE_SUFFIX: &str = ".json";
const CONFIG_LIMIT: u64 = 64 * 1024;
const MAX_RECIPIENT_DIRECTORIES: usize = 16;
const MAX_CONNECTIONS: usize = 16;
const NICKNAME: &str = "harw-onion-recovery";
const CONNECTION_BUDGET: Duration = Duration::from_secs(120);
const HANDSHAKE_BUDGET: Duration = Duration::from_secs(30);
const FRAME_INTERVAL: Duration = Duration::from_millis(500);

/// Local projection from the authenticated controller's completed journal.
pub(super) struct RecoveryExport {
    directory: PrivateDirectory,
    file_name: String,
    scope: RouteScope,
}

impl RecoveryExport {
    pub(super) fn open(path: &Path, scope: &RouteScope) -> Result<Self> {
        if scope.plane != RolloverPlane::Client {
            return Err("recovery export requires a Client rollover scope");
        }
        let commitment = scope
            .commitment()
            .map_err(|_| "invalid recovery export scope")?;
        Ok(Self {
            directory: PrivateDirectory::open(path)?,
            file_name: file_name(commitment),
            scope: scope.clone(),
        })
    }

    pub(super) fn publish(&self, view: &View) -> Result<()> {
        write_bundle(
            &self.directory,
            &self.file_name,
            &self.scope,
            &view.completed,
        )
    }
}

/// Project the signed history already verified by the exact journal owner.
pub(super) fn write_bundle(
    directory: &PrivateDirectory,
    name: &str,
    scope: &RouteScope,
    completed: &[HandoverState],
) -> Result<()> {
    if completed.is_empty() {
        return Ok(());
    }
    let transitions = completed
        .iter()
        .map(|state| {
            if &state.offer.offer.scope != scope {
                return Err("recovery export transition differs from enrolled scope");
            }
            let decision = state
                .decision
                .as_ref()
                .ok_or("recovery export transition has no decision")?;
            Ok((state.offer.clone(), decision.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let bytes = RecoveryBundle::to_json(&transitions)
        .map_err(|_| "could not encode rollover recovery export")?;
    directory.still_owned()?;
    directory.file(name)?;
    match write_atomic_at_with_outcome(
        directory.dir.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) => Ok(()),
        _ => Err("rollover recovery export durability could not be confirmed"),
    }
}

fn file_name(commitment: Digest) -> String {
    format!(
        "{FILE_PREFIX}{}{FILE_SUFFIX}",
        blake3::Hash::from_bytes(commitment)
    )
}

fn is_export_name(name: &str) -> bool {
    name.strip_prefix(FILE_PREFIX)
        .and_then(|rest| rest.strip_suffix(FILE_SUFFIX))
        .is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// The exact stored bytes and the single recipient they belong to. A renamed
/// or mixed file is refused; signatures are checked by the recipient.
fn read_bundle(directory: &PrivateDirectory, name: &str) -> Result<Option<(Vec<u8>, RouteScope)>> {
    directory.still_owned()?;
    let Some(file) = directory.file(name)? else {
        return Ok(None);
    };
    let bytes = read_bounded(file, MAX_RECOVERY_BUNDLE_BYTES as u64)?;
    let bundle =
        RecoveryBundle::from_json(&bytes).map_err(|_| "recovery export is damaged or unknown")?;
    let scope = match bundle.transitions() {
        [(first, _), rest @ ..]
            if first.offer.scope.plane == RolloverPlane::Client
                && rest
                    .iter()
                    .all(|(offer, _)| offer.offer.scope == first.offer.scope) =>
        {
            first.offer.scope.clone()
        }
        _ => return Err("recovery export does not belong to exactly one Client recipient"),
    };
    let commitment = scope
        .commitment()
        .map_err(|_| "invalid recovery export scope")?;
    if name != file_name(commitment) {
        return Err("recovery export name differs from its recipient");
    }
    Ok(Some((bytes, scope)))
}

fn read_bounded(file: std::fs::File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "private file could not be read")?;
    if bytes.len() as u64 > limit {
        return Err("private file exceeds its size limit");
    }
    Ok(bytes)
}

/// Export names and recipient labels of one service. Other files are ignored,
/// and an unusable export does not hide the healthy ones next to it.
fn recipients(
    directory: &PrivateDirectory,
    service: &str,
    recipient: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let names = read_dir_names(directory.dir.as_fd())
        .map_err(|_| "recovery export directory could not be read")?;
    let mut found = Vec::new();
    let mut unusable = false;
    for name in names.iter().filter_map(|name| name.to_str()) {
        if !is_export_name(name) {
            continue;
        }
        let scope = match read_bundle(directory, name) {
            Ok(Some((_, scope))) => scope,
            Ok(None) => continue,
            Err(_) => {
                unusable = true;
                continue;
            }
        };
        let label = recipient_label(&scope)?;
        if scope.service == service && recipient.is_none_or(|wanted| wanted == label) {
            found.push((name.to_owned(), label));
        }
    }
    if unusable {
        eprintln!("warning: at least one stored recovery history is damaged and was skipped");
    }
    Ok(found)
}

/// Show one recipient's history as a repeating QR sequence. Whoever scans it
/// learns the old and new addresses, but gains no access and no trust.
pub(super) fn show_qr(directory: &Path, service: &str, recipient: Option<&str>) -> Result<()> {
    let directory = PrivateDirectory::open(directory)?;
    let found = recipients(&directory, service, recipient)?;
    let name = match found.as_slice() {
        [] => return Err("no recovery history is stored for this service and recipient"),
        [(name, _)] => name,
        several => {
            for (_, label) in several {
                eprintln!("{label}");
            }
            return Err("several recipients have a history; choose one with --recipient");
        }
    };
    let (bytes, _) =
        read_bundle(&directory, name)?.ok_or("recovery export disappeared while reading")?;
    let frames = recovery_frames(&bytes).map_err(|_| "recovery export does not fit QR codes")?;
    let series = blake3::Hash::from_bytes(digest(&bytes)).to_hex();
    let series = series.get(..16).unwrap_or_default();

    let mut out = std::io::stdout().lock();
    let animated = out.is_terminal();
    loop {
        for (index, frame) in frames.iter().enumerate() {
            let code =
                qrcode::QrCode::with_error_correction_level(frame.as_bytes(), qrcode::EcLevel::L)
                    .map_err(|_| "recovery export does not fit QR codes")?;
            let image = code.render::<Dense1x2>().quiet_zone(true).build();
            let title = format!("{}/{}  {series}", index + 1, frames.len());
            show_frame(&mut out, &title, &image, animated)
                .map_err(|_| "QR codes could not be written")?;
            if animated {
                std::thread::sleep(FRAME_INTERVAL);
            }
        }
        if !animated {
            return Ok(());
        }
    }
}

fn show_frame(
    out: &mut impl std::io::Write,
    title: &str,
    image: &str,
    animated: bool,
) -> std::io::Result<()> {
    if !animated {
        writeln!(out, "{title}\n{image}")?;
        return out.flush();
    }
    // Fixed black on white: scanners do not read codes inverted by a dark theme.
    write!(out, "\x1b[2J\x1b[H")?;
    writeln!(
        out,
        "{title}  Needs a window of 90 x 48 characters. Ctrl-C ends."
    )?;
    for line in image.lines() {
        writeln!(out, "\x1b[38;5;16;48;5;231m{line}\x1b[0m")?;
    }
    out.flush()
}

/// Private configuration of the separate recovery service. Its node key,
/// Onion key, state and cache are never those of a gateway.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceConfig {
    version: u8,
    label: String,
    node_id: String,
    node_key_blake3: String,
    /// Absent only until `recovery-endpoint` has created the address.
    locator: Option<String>,
    service_state: PathBuf,
    service_cache: PathBuf,
    transport_peers_file: PathBuf,
    auth_socket: PathBuf,
    auth_peer_uid: u32,
    auth_token_file: Option<PathBuf>,
    /// Private exports of additional recipients.
    #[serde(default)]
    recipient_directories: Vec<PathBuf>,
}

struct ServiceStorage {
    state: PrivateDirectory,
    exports: Vec<PrivateDirectory>,
}

impl ServiceConfig {
    fn read(path: &Path) -> Result<Self> {
        let invalid = "recovery service configuration is unavailable or invalid";
        let parent = path.parent().ok_or(invalid)?;
        let name = path.file_name().and_then(OsStr::to_str).ok_or(invalid)?;
        let file = PrivateDirectory::open(parent)?.file(name)?.ok_or(invalid)?;
        let config: Self =
            serde_json::from_slice(&read_bounded(file, CONFIG_LIMIT)?).map_err(|_| invalid)?;
        if config.version != 1 || config.recipient_directories.len() > MAX_RECIPIENT_DIRECTORIES {
            return Err(invalid);
        }
        Ok(config)
    }

    /// Open every directory and hold the state lock against a second process.
    fn storage(&self, export: &Path) -> Result<ServiceStorage> {
        let state = PrivateDirectory::open(&self.service_state)?;
        let cache = PrivateDirectory::open(&self.service_cache)?;
        let exports = std::iter::once(export)
            .chain(self.recipient_directories.iter().map(PathBuf::as_path))
            .map(PrivateDirectory::open)
            .collect::<Result<Vec<_>>>()?;
        let all: Vec<_> = [&state, &cache].into_iter().chain(&exports).collect();
        require_disjoint(&all)?;
        flock(&state.dir, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| "recovery service state is already in use")?;
        Ok(ServiceStorage { state, exports })
    }

    fn locator(&self) -> Result<Option<OnionLocator>> {
        self.locator
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| "invalid recovery service address")
    }

    fn server(&self, port: u16) -> OnionServerConfig {
        let mut server = OnionServerConfig::new(&self.service_state, &self.service_cache);
        server.nickname = NICKNAME.to_owned();
        server.virtual_port = port;
        server
    }

    fn node(&self) -> Result<NodeId> {
        NodeId::try_from_str(&self.node_id).map_err(|_| "invalid recovery service node ID")
    }

    fn key_pin(&self) -> Result<Digest> {
        decode_hex(&self.node_key_blake3)
            .and_then(|pin| Digest::try_from(pin).ok())
            .filter(|pin| *pin != [0; 32])
            .ok_or("invalid recovery service node key pin")
    }

    /// The already provisioned AuthHub identity, checked against its pin.
    async fn local_node(&self) -> Result<LocalNode> {
        let node = self.node()?;
        let pin = self.key_pin()?;
        let token = self
            .auth_token_file
            .as_deref()
            .map(BearerToken::read_from_file)
            .transpose()
            .map_err(|_| "configured AuthHub credential is unavailable")?;
        let auth = AuthHubClient::new_uid_pinned(
            self.auth_socket.clone(),
            self.auth_peer_uid,
            token,
            ClientOptions::default(),
        )
        .map_err(|_| "invalid AuthHub socket configuration")?;
        let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, node.as_str())
            .map_err(|_| "invalid AuthHub node identity reference")?;
        let public_key = auth
            .public_key(&key)
            .await
            .map_err(|_| "could not read the provisioned AuthHub node key")?
            .into_vec();
        if node_key_fingerprint(&public_key) != Some(pin) {
            return Err("AuthHub node key does not match the configured pin");
        }
        let signer = AuthHubNodeSigner::new(Arc::new(HubSign(auth)), &node)
            .and_then(|signer| signer.with_self_check(public_key.clone()))
            .map_err(|_| "invalid AuthHub node signer")?;
        Ok(LocalNode::new(
            NodeIdentity {
                key_ref: format!("{NODE_IDENTITY_NAMESPACE}/{}", node.as_str()),
                node_id: node,
                public_key,
            },
            Arc::new(signer),
        ))
    }

    /// Only pinned devices may connect, and never under this service's own
    /// node or key.
    fn peers(&self) -> Result<PinnedPeers> {
        let pins = crate::session_serve_remote::read_peer_pins(&self.transport_peers_file)
            .map_err(|_| "recovery service peer pins are unavailable")?;
        let (peers, skipped) = parse_peers(&pins);
        let known = peer_key_fingerprints(&pins);
        let own = self.key_pin()?;
        if skipped != 0
            || known.is_empty()
            || known.contains_key(self.node()?.as_str())
            || known.values().any(|key| *key == own)
        {
            return Err("recovery service peer pins are empty, damaged or contain itself");
        }
        Ok(peers)
    }
}

/// Neither the same directory twice nor one inside another.
fn require_disjoint(directories: &[&PrivateDirectory]) -> Result<()> {
    let identity = |directory: &PrivateDirectory| {
        directory
            .dir
            .metadata()
            .map(|metadata| (metadata.dev(), metadata.ino()))
            .map_err(|_| "recovery service storage is unavailable")
    };
    for (index, one) in directories.iter().enumerate() {
        for other in &directories[..index] {
            if one.path.starts_with(&other.path)
                || other.path.starts_with(&one.path)
                || identity(one)? == identity(other)?
            {
                return Err("recovery exports, service state and cache must be disjoint");
            }
        }
    }
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "recovery service runtime is unavailable")
}

/// Print the connection document that devices pin once, over a trusted
/// channel. Creates the Onion key only while no address is configured.
pub(super) fn print_endpoint(directory: &Path, config: &Path) -> Result<()> {
    let config = ServiceConfig::read(config)?;
    let _storage = config.storage(directory)?;
    let expected = config.locator()?;
    let local = runtime()?.block_on(config.local_node())?;
    let server = config.server(
        expected
            .as_ref()
            .map_or(DEFAULT_VIRTUAL_PORT, OnionLocator::port),
    );
    let stored = OnionServer::stored_identity(&server)
        .map_err(|_| "recovery service Onion key could not be read")?;
    let locator = match (stored, expected) {
        (Some(stored), Some(expected)) if stored != expected => {
            return Err("recovery service Onion key differs from the configured address");
        }
        (Some(stored), _) => stored,
        (None, Some(_)) => return Err("the configured recovery address has no stored Onion key"),
        (None, None) => OnionServer::provision_identity(&server)
            .map_err(|_| "recovery service Onion key could not be created")?,
    };
    let document = serde_json::json!({
        "version": 1,
        "label": config.label,
        "server_node_id": local.identity.node_id.as_str(),
        "server_public_key_hex": data_encoding::HEXLOWER.encode(&local.identity.public_key),
        "onion": locator.to_string(),
    });
    // Printed only in the form that every client accepts.
    let profile = ConnectionProfile::from_json(&document.to_string())
        .map_err(|_| "recovery service label or identity is not valid")?;
    let text =
        serde_json::to_string(&profile).map_err(|_| "recovery service document unavailable")?;
    println!("{text}");
    Ok(())
}

/// Serve the stored histories read-only until SIGINT or SIGTERM.
pub(super) fn serve(directory: &Path, service: &str, config: &Path) -> Result<()> {
    let config = ServiceConfig::read(config)?;
    let ServiceStorage { state, exports } = config.storage(directory)?;
    let locator = config
        .locator()?
        .ok_or("configure the address printed by recovery-endpoint first")?;
    let peers = config.peers()?;
    let result = runtime()?.block_on(async {
        let transport = NodeTransportServer::new(
            config.local_node().await?,
            Arc::new(TranscriptWrappedVerifier::new(peers)),
            ServerOptions {
                max_connections: MAX_CONNECTIONS,
                ..ServerOptions::default()
            },
        )
        .map_err(|_| "recovery service transport is unavailable")?;
        let mut server = config.server(locator.port());
        server.expected_locator = Some(locator);
        let service = RecoveryService {
            exports: exports.into(),
            service: service.into(),
            live: Arc::new(AtomicBool::new(false)),
        };
        publish(transport, server, service)
            .await
            .map_err(|error| match error {
                OnionError::TeardownUnconfirmed => {
                    "recovery service shutdown could not be confirmed"
                }
                _ => "recovery service could not be published or ended unexpectedly",
            })
    });
    drop(state);
    result
}

/// Own the one Onion publisher of this process and join it before returning.
async fn publish(
    transport: NodeTransportServer,
    config: OnionServerConfig,
    service: RecoveryService,
) -> std::result::Result<(), OnionError> {
    let live = Arc::clone(&service.live);
    let accept = move |stream: AcceptedOnionStream| {
        let service = service.clone();
        let transport = transport.clone();
        async move {
            let (io, ingress) = stream.into_parts();
            if !service.live.load(Ordering::Acquire) || !ingress.publication().is_live() {
                return;
            }
            let handler = move |request| service.clone().answer(request);
            tokio::select! {
                biased;
                () = ingress.publication().retired() => {}
                _ = tokio::time::timeout(
                    CONNECTION_BUDGET,
                    transport.serve_io_fn(io, handler, HANDSHAKE_BUDGET),
                ) => {}
            }
        }
    };
    let mut shutdown = std::pin::pin!(crate::gateway::shutdown_signal());
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let mut launch = std::pin::pin!(OnionServer::launch_verified_until(
        config.clone(),
        |_| {},
        accept.clone(),
        cancelled,
    ));
    let server = tokio::select! {
        biased;
        () = shutdown.as_mut() => {
            // End only after the partial launch is joined.
            cancel.send_replace(true);
            return match launch.as_mut().await {
                Ok(server) => {
                    OnionSupervisor::start_verified(server, config, |_| {}, accept)
                        .stop_and_confirm()
                        .await
                }
                Err(OnionError::TeardownUnconfirmed) => Err(OnionError::TeardownUnconfirmed),
                Err(_) => Ok(()),
            };
        }
        started = launch.as_mut() => started?,
    };
    live.store(true, Ordering::Release);
    let mut supervisor = OnionSupervisor::start_verified(server, config, |_| {}, accept);
    let mut status = supervisor.status();
    let ended = status.wait_for(|state| {
        matches!(
            state,
            OnionPublisherStatus::Failed(_) | OnionPublisherStatus::Stopped
        )
    });
    let result = tokio::select! {
        biased;
        () = shutdown.as_mut() => Ok(()),
        _ = ended => Err(OnionError::Service("recovery publisher ended".to_owned())),
    };
    live.store(false, Ordering::Release);
    supervisor.stop_and_confirm().await?;
    result
}

#[derive(Clone)]
struct RecoveryService {
    exports: Arc<[PrivateDirectory]>,
    service: Arc<str>,
    live: Arc<AtomicBool>,
}

impl RecoveryService {
    /// Every refusal looks the same, so no peer learns of another recipient.
    fn answer(
        self,
        request: Request<Incoming>,
    ) -> impl Future<Output = Response<NodeBody>> + Send + 'static {
        let wanted = wanted_scope(&request);
        let channel = owner_process_channel_binding_of(&request);
        drop(request);
        async move {
            let bytes = match (wanted, channel) {
                (Some(wanted), Some(channel)) => self.read(wanted, channel).await,
                _ => None,
            };
            let Some(bytes) = bytes else {
                let mut response = Response::new(empty_body());
                *response.status_mut() = StatusCode::NOT_FOUND;
                return response;
            };
            let mut response = Response::new(full_body(bytes));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
    }

    async fn read(self, wanted: Digest, channel: OwnerProcessChannelBinding) -> Option<Vec<u8>> {
        let allowed = |scope: &RouteScope| {
            self.live.load(Ordering::Acquire)
                && !channel.is_dialer()
                && may_read(
                    scope,
                    &self.service,
                    channel.peer().node_id.as_str(),
                    // Only while this exact connection is live.
                    channel.verified_peer_key_fingerprint(),
                )
        };
        let exports = Arc::clone(&self.exports);
        let stored = tokio::task::spawn_blocking(move || stored_history(&exports, wanted))
            .await
            .ok()??;
        allowed(&stored.1).then_some(stored.0)
    }
}

fn wanted_scope<B>(request: &Request<B>) -> Option<Digest> {
    if request.method() != Method::GET || request.uri().path() != RECOVERY_PATH {
        return None;
    }
    request.uri().query().and_then(recovery_scope)
}

/// The latest published file, read again for every request.
fn stored_history(exports: &[PrivateDirectory], wanted: Digest) -> Option<(Vec<u8>, RouteScope)> {
    let name = file_name(wanted);
    exports
        .iter()
        .find_map(|directory| match read_bundle(directory, &name) {
            Ok(stored) => stored,
            Err(_) => {
                tracing::warn!("stored recovery history is unavailable or damaged");
                None
            }
        })
}

/// Only the enrolled device itself: node ID and the key proved on this channel.
fn may_read(scope: &RouteScope, service: &str, peer: &str, key: Option<Digest>) -> bool {
    scope.plane == RolloverPlane::Client
        && scope.service == service
        && scope.recipient_node == peer
        && key == Some(scope.recipient_fingerprint)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_protocol::channel::CLIENT_ONION_SERVICE;
    use harw_protocol::onion_rollover::{
        DecisionKind, ML_DSA_87_SIGNATURE_BYTES, RouteDecision, RouteOffer, RouteVersion,
        SignedDecision, SignedOffer, VERSION,
    };

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn scope(recipient: &str) -> RouteScope {
        RouteScope {
            deployment: "test-deployment".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: "host".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: recipient.into(),
            recipient_fingerprint: [2; 32],
            enrollment_revision: 10,
            policy_revision: 11,
            authority_id: "locator-authority".into(),
            authority_version: 2,
        }
    }

    /// Signatures are the recipient's concern, so any bytes do here.
    fn transition(
        scope: &RouteScope,
        generation: u64,
    ) -> TestResult<(SignedOffer, SignedDecision)> {
        let route = |generation, host: &str| RouteVersion {
            generation,
            locator: format!("{host}.onion:443"),
        };
        let offer = RouteOffer {
            version: VERSION,
            scope: scope.clone(),
            prior: route(
                1,
                "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead",
            ),
            prior_record: [3; 32],
            prior_lineage: [4; 32],
            prior_high_water: generation - 1,
            candidate: route(
                generation,
                "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd",
            ),
            rotation_id: [u8::try_from(generation)?; 16],
            probe_nonce: [5; 32],
            not_before_ms: 100,
            expires_at_ms: 200,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment()?,
            rotation_id: offer.rotation_id,
            candidate_generation: generation,
            decided_at_ms: 300,
            decision_epoch: generation,
            kind: DecisionKind::Abort,
        };
        let signature = vec![6; ML_DSA_87_SIGNATURE_BYTES];
        Ok((
            SignedOffer {
                offer,
                signature: signature.clone(),
            },
            SignedDecision {
                decision,
                signature,
            },
        ))
    }

    fn private(path: &Path) -> TestResult<PrivateDirectory> {
        std::fs::create_dir_all(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        Ok(PrivateDirectory::open(path)?)
    }

    fn store(directory: &PrivateDirectory, name: &str, bytes: &[u8]) -> TestResult {
        let path = directory.path.join(name);
        std::fs::write(&path, bytes)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    fn name(scope: &RouteScope) -> TestResult<String> {
        Ok(file_name(scope.commitment()?))
    }

    #[test]
    fn an_export_is_selected_by_service_and_label_only() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = private(root.path())?;
        let (one, two) = (scope("one"), scope("two"));
        for scope in [&one, &two] {
            let bytes = RecoveryBundle::to_json(&[transition(scope, 2)?])?;
            store(&directory, &name(scope)?, &bytes)?;
        }
        store(&directory, "client-recovery-note.json", b"other")?;
        store(&directory, &name(&one)?.to_uppercase(), b"other")?;
        store(&directory, &name(&scope("damaged"))?, b"other")?;

        assert_eq!(recipients(&directory, CLIENT_ONION_SERVICE, None)?.len(), 2);
        let label = recipient_label(&two)?;
        assert_eq!(
            recipients(&directory, CLIENT_ONION_SERVICE, Some(&label))?,
            [(name(&two)?, label.clone())]
        );
        assert!(recipients(&directory, "other-service", Some(&label))?.is_empty());
        assert!(recipients(&directory, CLIENT_ONION_SERVICE, Some("two"))?.is_empty());
        Ok(())
    }

    #[test]
    fn mixed_renamed_and_foreign_files_are_refused() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = private(root.path())?;
        let (one, two) = (scope("one"), scope("two"));
        let own = RecoveryBundle::to_json(&[transition(&one, 2)?])?;
        assert!(read_bundle(&directory, &name(&one)?)?.is_none());
        store(&directory, &name(&one)?, &own)?;
        let (bytes, stored) = read_bundle(&directory, &name(&one)?)?.ok_or("missing export")?;
        assert!(bytes == own && stored == one);

        store(&directory, &name(&two)?, &own)?;
        assert!(read_bundle(&directory, &name(&two)?).is_err());
        assert!(stored_history(&[directory], two.commitment()?).is_none());

        let directory = private(root.path())?;
        let mixed = RecoveryBundle::to_json(&[transition(&one, 2)?, transition(&two, 3)?])?;
        store(&directory, &name(&one)?, &mixed)?;
        assert!(read_bundle(&directory, &name(&one)?).is_err());
        let mut internal = one.clone();
        internal.plane = RolloverPlane::Internal;
        let foreign = RecoveryBundle::to_json(&[transition(&internal, 2)?])?;
        store(&directory, &name(&internal)?, &foreign)?;
        assert!(read_bundle(&directory, &name(&internal)?).is_err());
        Ok(())
    }

    #[test]
    fn only_the_enrolled_device_reads_its_history() -> TestResult {
        let own = scope("one");
        let key = Some([2; 32]);
        assert!(may_read(&own, CLIENT_ONION_SERVICE, "one", key));
        assert!(!may_read(&own, CLIENT_ONION_SERVICE, "two", key));
        assert!(!may_read(&own, CLIENT_ONION_SERVICE, "one", Some([3; 32])));
        assert!(!may_read(&own, CLIENT_ONION_SERVICE, "one", None));
        assert!(!may_read(&own, "other-service", "one", key));

        let path = harw_protocol::onion_rollover::recovery_path(own.commitment()?);
        let request =
            |method: Method, path: &str| Request::builder().method(method).uri(path).body(());
        assert_eq!(
            wanted_scope(&request(Method::GET, &path)?),
            Some(own.commitment()?)
        );
        assert_eq!(wanted_scope(&request(Method::POST, &path)?), None);
        assert_eq!(
            wanted_scope(&request(Method::GET, &format!("{path}0"))?),
            None
        );
        assert_eq!(wanted_scope(&request(Method::GET, RECOVERY_PATH)?), None);
        Ok(())
    }

    #[test]
    fn service_directories_must_not_overlap() -> TestResult {
        let root = tempfile::tempdir()?;
        let one = private(&root.path().join("one"))?;
        let two = private(&root.path().join("two"))?;
        let inner = private(&root.path().join("one/inner"))?;
        let again = PrivateDirectory::open(&root.path().join("one"))?;
        require_disjoint(&[&one, &two])?;
        assert!(require_disjoint(&[&one, &two, &inner]).is_err());
        assert!(require_disjoint(&[&two, &one, &again]).is_err());
        Ok(())
    }
}
