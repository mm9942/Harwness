//! Composition of terminal CLI commands with the selected enrolled profile.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use harw_node_transport::{TranscriptWrappedVerifier, node_key_fingerprint};
use harw_protocol::onion_rollover::Digest;
use harw_session_remote::terminal::{
    OpenIntent, TerminalConnection, TerminalError, TerminalEvent, TerminalSnapshot,
};
use harw_session_remote::{
    ConnectCancellation, ConnectionProfile, OnionClientConfig, OnionConnector,
};
use harw_tui::app::remote_terminal::{
    self, SavedTerminalOpen, TerminalConnectionFactory, TerminalOpenLookup, TerminalOpenRequest,
    TerminalSource,
};
use tokio::sync::OnceCell;

use crate::attach_cmd::{NodeCustodyConfig, NodeRoute, Target, load_node_identity, resolve_target};
use crate::cli::{AttachArgs, TerminalAction, TerminalArgs};

mod open_receipts;

use open_receipts::{Binding, Caller, Record, Store, store_error};

struct TerminalEnrollment {
    home: PathBuf,
    local_profile: String,
    pin_directory: PathBuf,
    pins: String,
    custody: NodeCustodyConfig,
    caller: Caller,
    local: harw_node_transport::LocalNode,
    connector: OnceCell<OnionConnector>,
}

impl TerminalEnrollment {
    async fn load(home: PathBuf, local_profile: String) -> Result<Self, String> {
        let pin_directory =
            crate::session_serve_remote::remote_state_dir_for_profile(&home, &local_profile)?;
        let pins = read_pins(&pin_directory)?;
        let custody = NodeCustodyConfig::load(&home, &local_profile)?;
        let local = load_node_identity(&home, &local_profile).await?;
        if local.node_id() != &custody.node {
            return Err("Terminal enrollment changed during selection.".into());
        }
        let caller = caller(
            &local_profile,
            local.node_id().as_str(),
            &local.identity.public_key,
        );
        Ok(Self {
            home,
            local_profile,
            pin_directory,
            pins,
            custody,
            caller,
            local,
            connector: OnceCell::new(),
        })
    }

    async fn connector(&self) -> Result<&OnionConnector, String> {
        self.connector
            .get_or_try_init(|| async {
                let (peers, _) = crate::session_listener::parse_peers(&self.pins);
                let verifier = Arc::new(TranscriptWrappedVerifier::new(peers));
                let tor_root = self.pin_directory.join("terminal-tor-client");
                let state = tor_root.join("state");
                let cache = tor_root.join("cache");
                for path in [&tor_root, &state, &cache] {
                    crate::session_serve::private_dir(path)?;
                }
                let connector = OnionConnector::launch(
                    self.local.clone(),
                    verifier,
                    &OnionClientConfig::new(state, cache),
                )
                .map_err(|error| error.to_string())?;
                Ok(connector)
            })
            .await
    }

    fn check_enrollment(&self) -> Result<NodeCustodyConfig, String> {
        let current = NodeCustodyConfig::load(&self.home, &self.local_profile)?;
        if harw_home::active_profile_name(&self.home) != self.local_profile
            || !current.same_custody(&self.custody)
            || read_pins(&self.pin_directory)? != self.pins
        {
            return Err(
                "enrolled profile or peer pins changed during the terminal operation".into(),
            );
        }
        Ok(current)
    }

    async fn require_same_identity(&self) -> Result<(), String> {
        let current = self.check_enrollment()?;
        let key = current.public_key(&current.authhub()?).await?;
        let _ = self.check_enrollment()?;
        if caller(&self.local_profile, current.node.as_str(), &key) != self.caller {
            return Err("The enrolled caller key changed during the terminal operation.".into());
        }
        Ok(())
    }
}

fn caller(profile: &str, node: &str, key: &[u8]) -> Caller {
    Caller {
        profile: profile.to_owned(),
        node: node.to_owned(),
        pin: blake3::hash(key).to_hex().to_string(),
    }
}

fn alias_target(alias: &str) -> Result<(String, String, String), String> {
    require_onion(resolve_target(&AttachArgs {
        in_process: false,
        rollover_preflight: false,
        rollover_recover: None,
        rollover_fetch: false,
        host: Some(alias.into()),
        socket: None,
        session: None,
    })?)
}

struct TerminalTarget {
    profile: ConnectionProfile,
    binding: Binding,
    enrollment: Arc<TerminalEnrollment>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    managed: Option<Arc<crate::attach_cmd::hosted::PinnedSource>>,
    managed_enrollment: Option<String>,
}

impl TerminalTarget {
    fn new(
        (alias, endpoint, expected_node): (String, String, String),
        enrollment: Arc<TerminalEnrollment>,
    ) -> Result<Self, String> {
        let mut selected = enrollment
            .pins
            .lines()
            .map(str::trim)
            .filter_map(|line| line.split_once('|'))
            .filter_map(|(node, key)| (node.trim() == expected_node).then(|| key.trim()));
        let pin = selected
            .next()
            .ok_or("selected host has no pinned key in the enrolled profile")?;
        if selected.next().is_some() {
            return Err("The terminal worker has an ambiguous enrolled pin".into());
        }
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": &alias,
                "server_node_id": &expected_node,
                "server_public_key_hex": pin,
                "onion": &endpoint,
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())?;
        if node_key_fingerprint(profile.public_key()).is_none() {
            return Err("selected host has an invalid pinned key".into());
        }
        let binding = Binding {
            alias,
            endpoint: blake3::hash(endpoint.as_bytes()).to_hex().to_string(),
            node: expected_node,
            pin: blake3::hash(profile.public_key()).to_hex().to_string(),
            caller: enrollment.caller.clone(),
        };
        Ok(Self {
            profile,
            binding,
            enrollment,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            managed: None,
            managed_enrollment: None,
        })
    }

    fn require_current_route(&self) -> Result<(), String> {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        match &self.managed {
            Some(source) => source.require_managed()?,
            None if crate::attach_cmd::target_rollover_present(
                &self.enrollment.home,
                &self.binding.alias,
            )? =>
            {
                return Err("The terminal's managed Onion selection changed.".into());
            }
            None => {}
        }
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        crate::attach_cmd::require_unmanaged_alias(&self.enrollment.home, &self.binding.alias)?;
        let (alias, endpoint, node) = alias_target(&self.binding.alias)?;
        if alias != self.binding.alias
            || node != self.binding.node
            || blake3::hash(endpoint.as_bytes()).to_hex().as_str() != self.binding.endpoint
        {
            return Err("The original terminal alias or route changed.".into());
        }
        Ok(())
    }

    fn binding_for_open(&self, origin: Option<Digest>) -> Result<Binding, String> {
        let mut binding = self.binding.clone();
        binding.endpoint = match (&self.managed_enrollment, origin) {
            (Some(enrollment), Some(origin)) => {
                format!(
                    "managed:{enrollment}:{}",
                    blake3::Hash::from_bytes(origin).to_hex()
                )
            }
            (None, None) => binding.endpoint,
            _ => {
                return Err("The terminal Open has no matching authenticated route binding".into());
            }
        };
        Ok(binding)
    }

    fn receipt_origin(&self, receipt: &Record) -> Result<Option<Digest>, String> {
        // Prior releases could persist the static alias hash for a managed route.
        // Preserve the record and treat its outcome as unknown without a signed origin.
        if receipt.binding.endpoint == self.binding.endpoint {
            receipt.require_binding(&self.binding)?;
            return Ok(None);
        }
        let enrollment = self
            .managed_enrollment
            .as_ref()
            .ok_or("The saved terminal Open belongs to a managed route")?;
        let prefix = format!("managed:{enrollment}:");
        let origin = receipt
            .binding
            .endpoint
            .strip_prefix(&prefix)
            .and_then(|hex| {
                let hash = blake3::Hash::from_hex(hex).ok()?;
                (hash.to_hex().as_str() == hex).then_some(*hash.as_bytes())
            })
            .ok_or("The saved terminal Open belongs to a different managed enrollment")?;
        receipt.require_binding(&self.binding_for_open(Some(origin))?)?;
        Ok(Some(origin))
    }

    fn store(&self, create: bool) -> Result<Store, String> {
        Store::open(
            &self.enrollment.home,
            &self.enrollment.local_profile,
            create,
        )
        .map_err(store_error)?
        .ok_or_else(|| "No terminal Open request is saved for this profile.".into())
    }

    async fn connect(&self) -> Result<TerminalConnection, String> {
        self.enrollment.require_same_identity().await?;
        self.require_current_route()?;
        let cancellation = ConnectCancellation::new();
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(source) = &self.managed {
            let owner = source
                .managed_owner()
                .await?
                .ok_or("Managed terminal enrollment changed")?;
            if !owner.matches_profile(&self.profile)
                || !owner.matches_recipient(&self.enrollment.local.identity)
            {
                return Err("Managed terminal enrollment changed".into());
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
            owner
                .synchronize_channel_before(deadline, &cancellation)
                .await
                .map_err(|error| error.to_string())?;
            self.require_current_route()?;
            let connection = owner
                .connect_monitored_terminal(deadline, &cancellation)
                .await
                .map_err(|error| error.to_string())?;
            self.enrollment.require_same_identity().await?;
            self.require_current_route()?;
            if connection.route_retired() {
                return Err("The managed Onion route retired during the terminal handshake".into());
            }
            return Ok(connection);
        }
        let connection = Box::pin(
            self.enrollment
                .connector()
                .await?
                .connect_terminal(&self.profile, &cancellation),
        )
        .await
        .map_err(|error| format!("{}: {error}", self.profile.label()))?;
        self.enrollment.require_same_identity().await?;
        self.require_current_route()?;
        Ok(connection)
    }
}

impl TerminalSource for TerminalTarget {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalConnection, String>> + Send + '_>> {
        Box::pin(TerminalTarget::connect(self))
    }

    fn save_open<'a>(
        &'a self,
        request: &'a TerminalOpenRequest,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        self.save_open_on(request, None)
    }

    fn save_open_on<'a>(
        &'a self,
        request: &'a TerminalOpenRequest,
        origin: Option<Digest>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.enrollment.require_same_identity().await?;
            self.require_current_route()?;
            self.store(true)?
                .reserve(&Record::new(self.binding_for_open(origin)?, request))
                .map_err(store_error)
        })
    }

    fn confirm_open(&self, request_id: &str) -> Result<(), String> {
        self.require_current_route()?;
        let store = self.store(false)?;
        let receipt = store.get(request_id).map_err(store_error)?;
        let origin = self.receipt_origin(&receipt)?;
        store.confirm(request_id, &self.binding_for_open(origin)?)
    }

    fn lookup_open<'a>(
        &'a self,
        request_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalOpenLookup, String>> + Send + 'a>> {
        Box::pin(async move {
            let receipt = self.store(false)?.get(request_id).map_err(store_error)?;
            let origin = self.receipt_origin(&receipt)?;
            self.enrollment.require_same_identity().await?;
            self.require_current_route()?;
            let snapshot = match self.managed_enrollment.as_ref() {
                Some(_) => {
                    #[cfg(all(target_os = "linux", feature = "onion"))]
                    if let (Some(source), Some(origin)) = (&self.managed, origin) {
                        let owner = source
                            .managed_owner()
                            .await?
                            .ok_or("Managed terminal enrollment changed")?;
                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(120);
                        let cancellation = ConnectCancellation::new();
                        owner
                            .synchronize_channel_before(deadline, &cancellation)
                            .await
                            .map_err(|error| error.to_string())?;
                        let profile = harw_session_remote::terminal::TerminalProfileInfo {
                            id: receipt.profile.clone(),
                            account: receipt.account.clone(),
                        };
                        owner
                            .lookup_terminal_open(
                                origin,
                                request_id,
                                &profile,
                                deadline,
                                &cancellation,
                            )
                            .await
                            .map_err(|error| error.to_string())?
                            .filter(|row| receipt.matches_snapshot(row))
                    } else {
                        None
                    }
                    #[cfg(not(all(target_os = "linux", feature = "onion")))]
                    return Err("This build cannot recover a managed terminal Open".into());
                }
                None => {
                    let mut connection = self.connect().await?;
                    if !receipt.permits_profile(connection.profiles()) {
                        return Err("The saved profile and account are not currently granted on the original worker.".into());
                    }
                    listed(&mut connection)
                        .await?
                        .into_iter()
                        .find(|row| receipt.matches_snapshot(row))
                }
            };
            self.enrollment.require_same_identity().await?;
            self.require_current_route()?;
            let mut projection = receipt.projection();
            let warning = if snapshot.is_some() {
                projection.confirmed = true;
                self.confirm_open(request_id).err().map(|error| {
                    format!("Local receipt confirmation could not be saved ({error}).")
                })
            } else if self.managed_enrollment.is_some() && origin.is_none() {
                Some("The saved Open lacks its signed origin. Its outcome remains unknown.".into())
            } else {
                None
            };
            Ok(TerminalOpenLookup {
                receipt: projection,
                snapshot,
                warning,
            })
        })
    }
}

/// The TUI's windows share this enrolled profile and its retained Tor runtime.
pub(crate) struct WorkspaceSources {
    home: PathBuf,
    local_profile: String,
    enrollment: OnceCell<Arc<TerminalEnrollment>>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    hosted: Option<Arc<crate::attach_cmd::hosted::PinnedSource>>,
}

impl WorkspaceSources {
    pub(crate) fn new(home: PathBuf) -> Self {
        let local_profile = harw_home::active_profile_name(&home);
        Self {
            home,
            local_profile,
            enrollment: OnceCell::new(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            hosted: None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn with_hosted(
        mut self,
        source: Arc<crate::attach_cmd::hosted::PinnedSource>,
    ) -> Self {
        self.hosted = Some(source);
        self
    }

    async fn target(&self, alias: &str) -> Result<TerminalTarget, String> {
        let target = alias_target(alias)?;
        if harw_home::active_profile_name(&self.home) != self.local_profile {
            return Err("the active enrollment changed after this terminal client started".into());
        }
        let enrollment = self
            .enrollment
            .get_or_try_init(|| async {
                TerminalEnrollment::load(self.home.clone(), self.local_profile.clone())
                    .await
                    .map(Arc::new)
            })
            .await?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let managed = crate::attach_cmd::target_rollover(
            &self.home,
            Target::Node {
                alias: target.0.clone(),
                endpoint: target.1.clone(),
                expected_node: target.2.clone(),
                route: NodeRoute::OnionOnly,
            },
            self.hosted.as_deref(),
        )
        .await?;
        let source = TerminalTarget::new(target, enrollment.clone())?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let source = if let Some(managed) = managed {
            let owner = managed
                .managed_owner()
                .await?
                .ok_or("Managed terminal enrollment changed")?;
            TerminalTarget {
                managed: Some(managed),
                managed_enrollment: Some(owner.enrollment_digest().to_string()),
                ..source
            }
        } else {
            source
        };
        Ok(source)
    }

    async fn current_caller(&self) -> Result<Caller, String> {
        if harw_home::active_profile_name(&self.home) != self.local_profile {
            return Err("The active enrollment changed after this terminal client started.".into());
        }
        let custody = NodeCustodyConfig::load(&self.home, &self.local_profile)?;
        let key = custody.public_key(&custody.authhub()?).await?;
        if harw_home::active_profile_name(&self.home) != self.local_profile
            || !NodeCustodyConfig::load(&self.home, &self.local_profile)?.same_custody(&custody)
        {
            return Err("The active enrollment changed during terminal receipt selection.".into());
        }
        Ok(caller(&self.local_profile, custody.node.as_str(), &key))
    }

    fn receipt_store(&self) -> Result<Option<Store>, String> {
        Store::open(&self.home, &self.local_profile, false).map_err(store_error)
    }

    fn saved_request(&self, id: &str) -> Result<Option<Record>, String> {
        let Some(store) = self.receipt_store()? else {
            return Ok(None);
        };
        match store.get(id) {
            Ok(receipt) => Ok(Some(receipt)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }
}

impl TerminalConnectionFactory for WorkspaceSources {
    fn select<'a>(
        &'a self,
        alias: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn TerminalSource>, String>> + Send + 'a>> {
        Box::pin(async move {
            self.target(alias)
                .await
                .map(|target| Box::new(target) as Box<dyn TerminalSource>)
        })
    }

    fn open_receipts(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SavedTerminalOpen>, String>> + Send + '_>> {
        Box::pin(async move {
            let current = self.current_caller().await?;
            let Some(store) = self.receipt_store()? else {
                return Ok(Vec::new());
            };
            let records = store.records().map_err(store_error)?;
            Ok(records
                .iter()
                .filter(|row| row.binding.caller == current)
                .map(Record::projection)
                .collect())
        })
    }

    fn recover_open<'a>(
        &'a self,
        request_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalOpenLookup, String>> + Send + 'a>> {
        Box::pin(async move {
            let current = self.current_caller().await?;
            let receipt = self
                .saved_request(request_id)?
                .ok_or("No terminal Open request with that ID is saved for this profile.")?;
            if receipt.binding.caller != current {
                return Err("The saved request belongs to a different enrolled caller.".into());
            }
            // Resolve only the saved alias, and refuse any changed route or pin
            // before connecting. A new enrollment cannot adopt an old request.
            let target = self.target(&receipt.binding.alias).await?;
            target.lookup_open(request_id).await
        })
    }
}

fn read_pins(directory: &Path) -> Result<String, String> {
    crate::session_serve_remote::read_private_peer_pins(directory)
        .map_err(|_| "private enrolled-profile peer pins are unavailable".into())
}

fn require_onion(target: Target) -> Result<(String, String, String), String> {
    let Target::Node {
        alias,
        endpoint,
        expected_node,
        route: NodeRoute::OnionOnly,
    } = target
    else {
        return Err("terminal commands require an explicitly pinned Onion host alias".into());
    };
    Ok((alias, endpoint, expected_node))
}

pub(crate) fn run(args: &TerminalArgs, home_override: Option<PathBuf>) -> Result<(), String> {
    if args.action.is_interactive() {
        remote_terminal::local_size().map_err(|error| error.to_string())?;
    }
    let home = crate::home::resolve_home(home_override)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let sources = WorkspaceSources::new(home);
        let target = Arc::new(sources.target(&args.host).await?);
        if let TerminalAction::List {
            request_id: Some(id),
        } = &args.action
            && sources.saved_request(id)?.is_some()
        {
            let found = target.lookup_open(id).await?;
            show_saved_lookup(&target, found);
            return Ok(());
        }
        let mut connection = target.connect().await?;
        match &args.action {
            TerminalAction::List { request_id } => {
                list(&target, &mut connection, request_id.as_deref()).await
            }
            TerminalAction::Open { execution_profile } => {
                open(&target, connection, execution_profile).await
            }
            TerminalAction::Attach {
                terminal,
                output_offset,
            } => {
                connection
                    .begin_attach(terminal, *output_offset)
                    .await
                    .map_err(display_error)?;
                match connection.next_event().await.map_err(display_error)? {
                    TerminalEvent::Attached(session) => {
                        interactive(&target, &mut connection, session, *output_offset).await
                    }
                    TerminalEvent::Refused(code) => Err(code.to_string()),
                    _ => Err("unexpected attach reply".into()),
                }
            }
            TerminalAction::Status { terminal } | TerminalAction::Close { terminal } => {
                if matches!(&args.action, TerminalAction::Close { .. }) {
                    connection
                        .begin_close(terminal)
                        .await
                        .map_err(display_error)?;
                } else {
                    connection
                        .begin_status(terminal)
                        .await
                        .map_err(display_error)?;
                }
                match connection.next_event().await.map_err(display_error)? {
                    TerminalEvent::Status(session) => {
                        print_session(&target, &session);
                        Ok(())
                    }
                    TerminalEvent::Refused(code) => Err(code.to_string()),
                    _ => Err("unexpected terminal status reply".into()),
                }
            }
        }
    })
}

async fn listed(connection: &mut TerminalConnection) -> Result<Vec<TerminalSnapshot>, String> {
    connection.begin_list().await.map_err(display_error)?;
    match connection.next_event().await.map_err(display_error)? {
        TerminalEvent::Listed(sessions) => Ok(sessions),
        TerminalEvent::Refused(code) => Err(code.to_string()),
        _ => Err("unexpected terminal list reply".into()),
    }
}

async fn list(
    target: &TerminalTarget,
    connection: &mut TerminalConnection,
    request: Option<&str>,
) -> Result<(), String> {
    let sessions = listed(connection).await?;
    if let Some(request) = request {
        if let Some(session) = sessions
            .iter()
            .find(|session| session.open_request_id == request)
        {
            print_session(target, session);
        } else {
            println!(
                "{}: no visible receipt for {request}; Open outcome remains unknown",
                target.profile.label()
            );
        }
    } else {
        for profile in connection.profiles() {
            println!(
                "{}\tprofile={}\taccount={}",
                target.profile.label(),
                profile.id,
                profile.account
            );
        }
        for session in sessions {
            print_session(target, &session);
        }
    }
    Ok(())
}

async fn open(
    target: &Arc<TerminalTarget>,
    mut connection: TerminalConnection,
    profile: &str,
) -> Result<(), String> {
    let size = remote_terminal::local_size().map_err(|error| error.to_string())?;
    let mut intent = OpenIntent::new(profile, size).map_err(display_error)?;
    publish_open_intent(
        &mut io::stderr().lock(),
        target.profile.label(),
        target.profile.node_id().as_str(),
        &target.enrollment.local_profile,
        profile,
        intent.request_id(),
    )
    .map_err(|error| format!("could not publish terminal Open request ID: {error}"))?;
    let request = TerminalOpenRequest {
        request_id: intent.request_id().to_owned(),
        account: connection
            .profiles()
            .iter()
            .find(|approved| approved.id == profile)
            .ok_or("Terminal grant refused for the selected execution profile.")?
            .account
            .clone(),
        profile: profile.to_owned(),
        size,
    };
    target
        .save_open_on(&request, connection.managed_route_record())
        .await?;
    let event = match connection.begin_open(&mut intent).await {
        Ok(()) => connection.next_event().await,
        Err(error) => Err(error),
    };
    match event {
        Ok(TerminalEvent::Opened(session)) => {
            confirm_printing_warning(target, &request.request_id);
            interactive(target, &mut connection, session, 0).await
        }
        Ok(TerminalEvent::OpenReceipt(session)) => {
            confirm_printing_warning(target, &request.request_id);
            print_session(target, &session);
            Ok(())
        }
        Err(error @ TerminalError::OutcomeUnknown(_)) => {
            drop(connection);
            let found = target
                .lookup_open(&request.request_id)
                .await
                .map_err(|lookup| {
                    format!(
                        "{error}. Request {} is saved. Lookup failed ({lookup}).",
                        request.request_id
                    )
                })?;
            let observed = found.snapshot.is_some();
            show_saved_lookup(target, found);
            if observed {
                Ok(())
            } else {
                Err(format!(
                    "{error}. Open request {} remains unresolved.",
                    request.request_id
                ))
            }
        }
        outcome => {
            let error = match outcome {
                Ok(TerminalEvent::Refused(code)) => code.to_string(),
                Ok(_) => "Unexpected terminal Open reply".to_owned(),
                Err(error) => display_error(error),
            };
            Err(format!(
                "{error}. Open request {} is saved for recovery.",
                request.request_id
            ))
        }
    }
}

fn confirm_printing_warning(target: &TerminalTarget, id: &str) {
    if let Err(error) = target.confirm_open(id) {
        eprintln!("Open {id}: local receipt confirmation could not be saved ({error}).");
    }
}

fn show_saved_lookup(target: &TerminalTarget, found: TerminalOpenLookup) {
    if let Some(session) = found.snapshot {
        print_session(target, &session);
    } else {
        println!(
            "{}: no visible receipt for {}; the bounded List is inconclusive",
            target.profile.label(),
            found.receipt.request.request_id
        );
    }
    if let Some(warning) = found.warning {
        eprintln!("{warning}");
    }
}

fn publish_open_intent(
    output: &mut impl io::Write,
    alias: &str,
    node: &str,
    enrollment: &str,
    profile: &str,
    request: &str,
) -> io::Result<()> {
    writeln!(
        output,
        "Terminal Open request {request} on host {alias} ({node}) as local profile {enrollment}, execution profile {profile}",
    )?;
    output.flush()
}

async fn interactive(
    target: &Arc<TerminalTarget>,
    connection: &mut TerminalConnection,
    mut session: TerminalSnapshot,
    mut offset: u64,
) -> Result<(), String> {
    let account = connection
        .profiles()
        .iter()
        .find(|profile| profile.id == session.profile)
        .map(|profile| profile.account.as_str())
        .ok_or("selected terminal account is unavailable")?;
    let caption = format!(
        "{} / {} · {}@{}",
        target.profile.label(),
        connection.authenticated_node().as_str(),
        account,
        session.profile
    );
    // Every successor repeats the identity, route and pin checks of `connect`.
    let source = Arc::clone(target);
    let dial = move || {
        let source = Arc::clone(&source);
        async move { TerminalSource::connect(source.as_ref()).await }
    };
    match remote_terminal::run(connection, &mut session, &caption, &mut offset, dial).await {
        Ok(outcome) => {
            print_session(target, &outcome.snapshot);
            println!("applied_output_offset={offset}");
            if outcome.unconfirmed_input {
                eprintln!("Pending terminal input has no confirmed outcome.");
            }
            Ok(())
        }
        Err(error) => Err(format!(
            "{error}; terminal={}:{} applied_output_offset={offset}",
            session.handle.id, session.handle.epoch
        )),
    }
}

fn print_session(target: &TerminalTarget, session: &TerminalSnapshot) {
    println!(
        "{}\t{}:{}\tprofile={}\t{:?}\trequest={}\toutput={}..{}\texit={:?}\tsignal={:?}",
        target.profile.label(),
        session.handle.id,
        session.handle.epoch,
        session.profile,
        session.state,
        session.open_request_id,
        session.output_start,
        session.output_end,
        session.exit_code,
        session.signal,
    );
}

fn display_error(error: TerminalError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_request_identity_is_flushed_to_the_operator() -> io::Result<()> {
        let mut output = io::BufWriter::new(Vec::new());
        let request = "11111111111111111111111111111111";
        publish_open_intent(&mut output, "lab", "lab-node", "local", "ops", request)?;
        let visible = String::from_utf8_lossy(output.get_ref());
        assert!(visible.contains(request));
        assert!(
            visible.contains("host lab (lab-node) as local profile local, execution profile ops")
        );
        assert!(output.buffer().is_empty());
        Ok(())
    }

    #[test]
    fn direct_and_unix_targets_cannot_connect_to_terminal() {
        assert!(require_onion(Target::Unix("/tmp/test.sock".into())).is_err());
        assert!(
            require_onion(Target::Node {
                alias: "lab".into(),
                endpoint: "127.0.0.1:8080".into(),
                expected_node: "node".into(),
                route: NodeRoute::DirectOptIn
            })
            .is_err()
        );
    }
}
