//! Desktop in-process attachment. Only the connection source is local.
//! SessionHost owns the turn, durable transcript, cursors and approval actor.

mod line;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(in crate::attach_cmd::hosted) mod personal;
mod pin;
#[cfg(target_os = "linux")]
mod plan_status;
#[cfg(test)]
mod tests;

use std::{io::IsTerminal, path::PathBuf, sync::Arc, time::Duration};

use harw_core::{ModelError, ModelFuture, ModelProvider, ModelRequest};
use harw_local_host::{HostRights, LocalHost, LocalHostConfig, LocalOwner};
use harw_protocol::{PortError, PortFuture, SessionPort};
use harw_tui::hosted::{HostedConnector, HostedMutation};
use harw_types::{IngressSurface, PermissionTier};

use super::receipts::{Caller, Entry, Journal};
use crate::cli::AttachArgs;
use pin::Pin;

pub(in crate::attach_cmd) fn run(args: &AttachArgs, home: Option<PathBuf>) -> Result<(), String> {
    if !args.in_process
        || args.host.is_some()
        || args.socket.is_some()
        || args.rollover_preflight
        || args.rollover_recover.is_some()
        || args.rollover_fetch
    {
        return Err("Für die lokale Sitzung ist kein externes Ziel zulässig.".into());
    }
    let home = crate::home::resolve_home(home)?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let pin = Arc::new(Pin::acquire(&home, &cwd).map_err(|error| error.to_string())?);
    let spec = crate::runtime_entry::runtime_spec(
        harw_runtime::EntryKind::SessionHost,
        &pin.home,
        &pin.workspace,
        crate::runtime_entry::local_principal(IngressSurface::Tui),
    );
    let (config, _) = harw_runtime::load_config_for_profile(&spec, &pin.profile)
        .map_err(|error| error.to_string())?;
    pin.current().map_err(|error| error.to_string())?;
    let resolver = crate::secret_store::open_configured_secret_resolver_for_active_provider(
        &pin.home, &config,
    )?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let provider = {
        let _entered = runtime.enter();
        crate::build_serve_provider(&config, Some(&pin.home), resolver.as_ref())?
    };
    let sources = harw_tui::TuiClientSources::default();
    // The local owner has no device identity, so this host never offers the
    // requests for device access itself.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    let sources = match crate::chat::access_source::for_profile(&pin.home, &pin.profile) {
        Some(access) => sources.with_access_requests(access),
        None => sources,
    };
    let source = Source::open(pin, Arc::from(provider))?;
    #[cfg(target_os = "linux")]
    let source = plan_status::offer(source, args.session.as_deref())?;
    let source = Arc::new(source);
    let result = runtime.block_on(async {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            harw_tui::hosted::run_hosted_attach(source.clone(), args.session.clone(), sources)
                .await
                .map_err(|error| error.to_string())
        } else {
            line::run(source.clone(), args.session.as_deref()).await
        }
    });
    source.host.shutdown();
    // Hold the writer lock through cancellation of all tasks using this host.
    drop(runtime);
    drop(source);
    result
}

struct Source {
    host: LocalHost,
    plan_status: bool,
    pin: Arc<Pin>,
    node: String,
    caller: Caller,
}

impl Source {
    fn open(pin: Arc<Pin>, model: Arc<dyn ModelProvider>) -> Result<Self, String> {
        pin.current().map_err(|error| error.to_string())?;
        let owner = LocalOwner::for_uid(pin.uid, PermissionTier::Operator);
        let caller = Caller {
            node: owner.id.clone(),
            // The local journal is a separate private per-workspace directory.
            // There is no remote device key or fabricated node identity.
            key_fingerprint: pin.fingerprint.clone(),
        };
        let config = LocalHostConfig {
            owner,
            home: pin.home.clone(),
            workspace: pin.workspace.clone(),
            state_dir: pin.state.clone(),
            rights: HostRights {
                workspace_root: Some(pin.workspace.clone()),
                ..HostRights::operator()
            },
        };
        let model = Arc::new(PinnedProvider {
            pin: pin.clone(),
            model,
        });
        #[cfg(all(unix, feature = "onion-agent-tools-client"))]
        let host = LocalHost::open_client_with_remote_folders(config, model, folder_opener(&pin));
        #[cfg(not(all(unix, feature = "onion-agent-tools-client")))]
        let host = LocalHost::open_client(config, model);
        let host = host.map_err(|error| error.to_string())?;
        pin.current().map_err(|error| error.to_string())?;
        let node = format!("local-{}", &pin.fingerprint[..16]);
        Ok(Self {
            host,
            plan_status: false,
            pin,
            node,
            caller,
        })
    }

    fn journal(&self) -> Result<Journal, PortError> {
        self.verify()?;
        let journal = Journal::open(self.host.state_dir())?;
        self.verify()?;
        Ok(journal)
    }
}

/// Connects the remote folders the owner selects, only while this workspace
/// and profile are the ones the host was opened for.
#[cfg(all(unix, feature = "onion-agent-tools-client"))]
fn folder_opener(pin: &Arc<Pin>) -> harw_local_host::remote_folder::RemoteFolderOpener {
    let open = crate::tool_cmd::remote::folder_opener(pin.home.clone(), pin.profile.clone());
    let pin = Arc::clone(pin);
    Arc::new(move |path, cancel| {
        let open = Arc::clone(&open);
        let pin = Arc::clone(&pin);
        Box::pin(async move {
            let changed = |_| "local session binding changed".to_owned();
            pin.current().map_err(changed)?;
            let folder = open(path, cancel).await?;
            if let Err(error) = pin.current() {
                folder.retire();
                return Err(changed(error));
            }
            Ok(folder)
        })
    })
}

impl HostedConnector for Source {
    fn supports_plan_status(&self) -> bool {
        self.plan_status
    }

    fn alias(&self) -> &str {
        "local"
    }
    fn node(&self) -> &str {
        &self.node
    }
    fn verify(&self) -> Result<(), PortError> {
        if self.host.host().is_draining() || self.pin.current().is_err() {
            return Err(PortError::Revoked);
        }
        Ok(())
    }
    fn workers(&self) -> Result<Vec<Arc<dyn HostedConnector>>, PortError> {
        self.verify()?;
        Ok(Vec::new())
    }
    fn verify_caller(&self) -> PortFuture<'_, ()> {
        Box::pin(async move { self.verify() })
    }
    fn begin_mutation(
        &self,
        id: &str,
        operation: &str,
        session: Option<&str>,
    ) -> Result<Box<dyn HostedMutation>, PortError> {
        let pending = self.journal()?.begin(Entry {
            id: id.to_owned(),
            operation: operation.to_owned(),
            session: session.map(str::to_owned),
            alias: self.alias().to_owned(),
            node: self.node.clone(),
            pin: self.pin.fingerprint.clone(),
            caller: Some(self.caller.clone()),
        })?;
        // Never dispatch after a file replacement during receipt publication.
        self.verify()?;
        Ok(pending)
    }
    fn receipts(&self) -> Result<Vec<String>, PortError> {
        Ok(self.journal()?.local_labels(&self.caller))
    }
    fn review(&self, id: &str) -> Result<(), PortError> {
        self.journal()?
            .review(id, self.node(), &self.pin.fingerprint, &self.caller)
    }
    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
        Box::pin(async move {
            self.verify()?;
            let port = self.host.connect_owner().map_err(|_| PortError::Revoked)?;
            self.verify()?;
            Ok(Arc::new(port) as Arc<dyn SessionPort>)
        })
    }
}

/// A turn can outlive the UI action that started it. Fence provider calls
/// separately, including tool continuations and late replies after a switch.
struct PinnedProvider {
    pin: Arc<Pin>,
    model: Arc<dyn ModelProvider>,
}

impl ModelProvider for PinnedProvider {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let stale = |_| ModelError::RequestFailed("local session binding changed".into());
            self.pin.current().map_err(stale)?;
            let pin = Arc::clone(&self.pin);
            let response = harw_provider_http::ExactRequestAdmission::with_scope(
                move || pin.current().is_ok(),
                self.model.respond(request),
            )
            .await;
            self.pin.current().map_err(stale)?;
            response
        })
    }
    fn pinned_model_id(&self) -> Option<String> {
        self.model.pinned_model_id()
    }
    fn pinned_provider_id(&self) -> Option<String> {
        self.model.pinned_provider_id()
    }
    fn pacing_wait(&self) -> Option<Duration> {
        self.model.pacing_wait()
    }
}
