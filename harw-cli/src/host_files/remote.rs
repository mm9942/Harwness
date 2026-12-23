//! The enrolled hosts of the active profile.
//!
//! All of them share one enrolment and one Tor client. A changed alias, pin,
//! profile or custody ends the old connections before new ones are opened.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use harw_node_transport::node_key_fingerprint;
use harw_sealed_files::client::HostError;
use harw_tool_hosts::HostFail;
use harwness_sdk::{CloudFilesError, SealedFilesHome};
use tokio::runtime::{Handle, RuntimeFlavor};

use super::{
    Client, Dial, Directory, Host, NOT_AVAILABLE, WriteCommand, blocking, hex_fingerprint, lock,
    notice,
};
use crate::attach_cmd::hosted::{EnrolledHost, EnrolledHosts};

const ONE_THREAD: &str = "The owner's hosts cannot be reached from this kind of run. Use the \
                          interactive chat of harw or its gateway.";

struct Loaded {
    enrolled: Arc<EnrolledHosts>,
    /// Each host with the enrolment it was made from.
    hosts: Vec<(Option<Arc<EnrolledHost>>, Arc<Host>)>,
}

/// The aliases with a protected route.
pub(super) struct Enrolled {
    home: PathBuf,
    /// The profile of the private directory. Hosts of another one never use it.
    profile: String,
    loading: tokio::sync::Mutex<()>,
    loaded: Mutex<Option<Loaded>>,
}

impl Enrolled {
    pub(super) fn new(home: PathBuf, profile: String) -> Self {
        Self {
            home,
            profile,
            loading: tokio::sync::Mutex::default(),
            loaded: Mutex::default(),
        }
    }

    fn known(&self) -> Option<Arc<EnrolledHosts>> {
        lock(&self.loaded)
            .as_ref()
            .map(|loaded| Arc::clone(&loaded.enrolled))
    }

    /// The host that was already made from exactly this enrolment.
    fn made(&self, from: &Arc<EnrolledHost>) -> Option<Arc<Host>> {
        lock(&self.loaded)
            .as_ref()?
            .hosts
            .iter()
            .find(|(source, _)| {
                source
                    .as_ref()
                    .is_some_and(|source| Arc::ptr_eq(source, from))
            })
            .map(|(_, host)| Arc::clone(host))
    }

    async fn hosts(&self, keys: &Arc<SealedFilesHome>) -> Result<Vec<Arc<Host>>, HostFail> {
        // The Tor client needs worker threads of its own.
        if Handle::current().runtime_flavor() != RuntimeFlavor::MultiThread {
            return Err(notice(ONE_THREAD));
        }
        let _only_one = self.loading.lock().await;
        let home = self.home.clone();
        let profile = blocking(move || harw_home::active_profile_name(&home)).await;
        if profile.as_ref() != Some(&self.profile) {
            return Err(notice(NOT_AVAILABLE));
        }
        let enrolled = Arc::new(
            EnrolledHosts::load(&self.home, self.known().as_deref())
                .await
                .map_err(|_| notice(NOT_AVAILABLE))?,
        );
        let mut hosts: Vec<(Option<Arc<EnrolledHost>>, Arc<Host>)> = Vec::new();
        for source in enrolled.hosts() {
            // Two aliases of one node are one host.
            if hosts.iter().any(|(_, host)| host.id == source.node()) {
                continue;
            }
            let host = match self.made(source) {
                Some(host) => host,
                None => Arc::new(remote_host(source, keys)),
            };
            hosts.push((Some(Arc::clone(source)), host));
        }
        for (node, alias) in enrolled.unusable() {
            if !hosts.iter().any(|(_, host)| host.id == *node) {
                hosts.push((None, Arc::new(unusable_host(node, alias))));
            }
        }
        let shown = hosts.iter().map(|(_, host)| Arc::clone(host)).collect();
        *lock(&self.loaded) = Some(Loaded { enrolled, hosts });
        Ok(shown)
    }
}

impl Directory for Enrolled {
    fn load<'a>(
        &'a self,
        keys: &'a Arc<SealedFilesHome>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Arc<Host>>, HostFail>> + Send + 'a>> {
        Box::pin(self.hosts(keys))
    }

    fn current(&self) -> bool {
        self.known().is_some_and(|enrolled| enrolled.current())
    }
}

fn sdk_fail(error: CloudFilesError) -> HostFail {
    match error {
        CloudFilesError::IdentityChanged => HostError::IdentityChanged.into(),
        CloudFilesError::Unsupported => HostError::Unsupported.into(),
        _ => HostError::Offline.into(),
    }
}

/// The host itself knows how it calls this computer and where its policy is.
fn write_command(
    node: &str,
    fingerprint: String,
    tenant: impl Fn() -> Option<String> + Send + Sync + 'static,
) -> WriteCommand {
    WriteCommand {
        state_dir: None,
        source: node.to_owned(),
        owner_root: false,
        tenant: Box::new(tenant),
        device: None,
        fingerprint,
    }
}

fn remote_host(source: &Arc<EnrolledHost>, keys: &Arc<SealedFilesHome>) -> Host {
    let node = source.node().to_owned();
    let own = node_key_fingerprint(&source.identity().public_key);
    let (home, pinned) = (Arc::clone(keys), source.fingerprint());
    let known = node.clone();
    let writing = write_command(
        &node,
        own.map_or_else(|| "<KEY>".to_owned(), hex_fingerprint),
        move || home.tenant(&known, &pinned),
    );
    let checked = Arc::clone(source);
    let (source, keys) = (Arc::clone(source), Arc::clone(keys));
    let name = source.alias().to_owned();
    let dial: Dial = Box::new(move || {
        let (source, keys) = (Arc::clone(&source), Arc::clone(&keys));
        Box::pin(async move {
            let files = source.files().await.map_err(|changed| {
                HostFail::from(if changed {
                    HostError::IdentityChanged
                } else {
                    HostError::Offline
                })
            })?;
            let (host, retire) = files.sealed_client(&keys).map_err(sdk_fail)?;
            Ok(Client::new(host, move || retire.retire()))
        })
    });
    Host::new(
        node,
        name,
        Arc::new(move || checked.verify()),
        HostError::IdentityChanged,
        writing,
        dial,
    )
}

/// A host whose pin or route cannot be used stays visible and is never dialed.
fn unusable_host(node: &str, alias: &str) -> Host {
    Host::new(
        node.to_owned(),
        alias.to_owned(),
        Arc::new(|| false),
        HostError::IdentityChanged,
        write_command(node, "<KEY>".to_owned(), || None),
        Box::new(|| Box::pin(async { Err(HostError::IdentityChanged.into()) })),
    )
}
