//! The `hosts.*` tools of a server or desktop: files and commands on the
//! owner's hosts.
//!
//! Other hosts are reached with the right that each of them gave this
//! computer's own enrolment. This machine itself is reached without a network,
//! only for a message of an enrolled device and only with that device's right.
//! Nothing here gives, asks for or widens a right, and an uncertain change or
//! command is never sent twice.
//!
//! A chat at this computer asks for each change with the complete text of
//! [`question_text`]. A free shell line runs only if exactly this text was
//! approved in its own window.
//!
//! One [`Hub`] per profile and process holds the keys, the records of started
//! commands and the resumable transfers. Only one process at a time writes
//! them; the others can still read and change files on the hosts.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harw_config::UiLanguage;
use harw_protocol::cloud_files_v2::{
    Change, ChangeResult, FileOrigin, FileRow, HostExport, HostRefusal, RunProfile,
};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_runtime::{AssemblyContributor, AssemblyInputs, AssemblyParts, RuntimeResult};
use harw_sealed_files::client::{
    CarrierError, CarrierFuture, FrameCarrier, FrameLane, HostClient, HostError, KnownHost, Lane,
    SearchResult, TextPiece,
};
use harw_sealed_files::keys::{FileEnd, FileKeys, FileRoute};
use harw_sealed_files::store::{KeyWrap, StoreError, TransferStore};
use harw_sealed_files::transfer::{
    EngineError, EngineOptions, Hosts, LocalError, LocalFiles, LocalRule, Sink, Source,
    TransferEngine, TransferState,
};
use harw_tool_hosts::{
    Confirmation, CopyOrder, EditPlaces, HOSTS_COPY_TOOL, HostAction, HostEntry, HostFail,
    HostFiles, HostFuture, HostJob, HostQuery, HostReview, HostToolProvider, PlaceKind,
    QuestionPlace, RunOrder, confirming, expression_question, shown_diff,
};
use harw_tools::{ToolCall, ToolExecutionContext};
use harw_tui::approval::take_shown_line;
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::NodeId;
use harwness_sdk::SealedFilesHome;
use tokio::time::{sleep, timeout_at};

mod copies;
mod jobs;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod own_machine;
mod remote;
#[cfg(all(test, target_os = "linux", feature = "onion"))]
mod tests;
mod workspace;

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) use copies::{AttachedFile, attached_file};
#[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
pub(crate) use own_machine::install_own_commands;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) use own_machine::{OwnMachine, Sender, own_commands};

const NOTE: &str = "It uses the right that each host gave this computer's own enrolment; it \
                    cannot give rights.";
#[cfg(all(target_os = "linux", feature = "onion"))]
const SENDER_NOTE: &str = "On this machine itself it uses the right of the device that sent the \
                           message.";

const LIST_AGE: Duration = Duration::from_secs(60);
const FACTS_AGE: Duration = Duration::from_secs(30);
/// Limit of one list or status call. A slower host has unknown values then.
const HOSTS_WAIT: Duration = Duration::from_secs(25);
/// Pause before running transfers look at the enrolment again.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
const TRANSFER_MEMORY: usize = 4 * 1024 * 1024;
const DIRECTORY: &str = "host-files";
const TRANSFERS: &str = "transfers";
/// The scope of jobs that were started at this computer itself.
const LOCAL_SCOPE: &str = "local";

const NOT_AVAILABLE: &str = "The owner's hosts are not available now. Try again later.";
const STORE_LOST: &str = "The private store for hosts on this computer cannot be used now. \
                          Nothing was started.";
const NO_HOST: &str = "No host is enrolled on this computer. The owner can add one: a harw host \
                       alias with the node id and the .onion address of the host, and the pinned \
                       key of that node in this profile.";
const HOST_GONE: &str = "This host is no longer enrolled on this computer. Use hosts.list.";
const OTHER_PROCESS: &str = "Another harw process holds the transfers; nothing was started. It \
                             can be tried again when that process has ended. Reading and changing \
                             files works meanwhile.";

type Check = Arc<dyn Fn() -> bool + Send + Sync>;
type Dialing = Pin<Box<dyn Future<Output = Result<Client, HostFail>> + Send>>;
/// Builds a new client. It must not wait for the network.
type Dial = Box<dyn Fn() -> Dialing + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn notice(text: &str) -> HostFail {
    HostFail::Notice(text.to_owned())
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

/// Milliseconds since 1970. A clock before that opens no visit.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .unwrap_or_default()
}

fn hex_fingerprint(fingerprint: [u8; 32]) -> String {
    blake3::Hash::from_bytes(fingerprint).to_hex().to_string()
}

// --- Clients -------------------------------------------------------------

/// A sealed client and what ends its connections at once.
struct Client {
    host: Arc<HostClient>,
    end: Box<dyn Fn() + Send + Sync>,
}

impl Client {
    fn new(host: Arc<HostClient>, end: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            host,
            end: Box::new(end),
        }
    }

    fn retire(&self) {
        (self.end)();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.retire();
    }
}

/// Stands for a host that cannot be dialed now: known, but without connection.
struct NoCarrier(CarrierError);

impl FrameCarrier for NoCarrier {
    fn lane(&self, _lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
        Box::pin(async { Err(self.0) })
    }

    fn learned(&self, _tenant: &str, _issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {}

    fn retire(&self) {}
}

fn no_client(error: CarrierError) -> Option<Arc<Client>> {
    // Never used for a visit, because no connection is ever opened.
    let end = FileEnd {
        node: NodeId::try_from_str("unavailable").ok()?,
        fingerprint: [0; 32],
    };
    let known = KnownHost {
        route: FileRoute {
            host: end.clone(),
            client: end,
            tenant: None,
        },
        issuer: None,
    };
    let keys = Arc::new(FileKeys::generate().ok()?);
    let host = HostClient::new(Arc::new(NoCarrier(error)), keys, known);
    Some(Arc::new(Client::new(Arc::new(host), || {})))
}

/// The hosts of the transfer engine, by [`Host::key`].
#[derive(Default)]
struct TransferHosts(Mutex<BTreeMap<String, Arc<Client>>>);

impl TransferHosts {
    /// Whether it is another client than before.
    fn put(&self, key: &str, client: Arc<Client>) -> bool {
        let new = Arc::clone(&client);
        // The old one ends outside the lock.
        let old = lock(&self.0).insert(key.to_owned(), client);
        old.is_none_or(|old| !Arc::ptr_eq(&old, &new))
    }

    /// The host stays known, so its transfers wait instead of failing.
    fn suspend(&self, key: &str, error: CarrierError) {
        if let Some(client) = no_client(error) {
            self.put(key, client);
        }
    }

    fn forget(&self, key: &str) {
        let _old = lock(&self.0).remove(key);
    }
}

impl Hosts for TransferHosts {
    fn client(&self, host: &str) -> Option<Arc<HostClient>> {
        lock(&self.0)
            .get(host)
            .map(|client| Arc::clone(&client.host))
    }
}

// --- One host ------------------------------------------------------------

/// What a host told about itself. `None` means not known now.
#[derive(Clone, Default)]
struct Facts {
    online: Option<bool>,
    exports: Option<Vec<HostExport>>,
    profiles: Option<Vec<RunProfile>>,
}

impl Facts {
    fn of(
        exports: Result<Vec<HostExport>, HostError>,
        profiles: Result<Vec<RunProfile>, HostError>,
    ) -> Self {
        let online = match &exports {
            Ok(_) => Some(true),
            Err(HostError::Offline) => Some(false),
            Err(_) => None,
        };
        let profiles = match profiles {
            Ok(profiles) => Some(profiles),
            // The host says that it offers this device none.
            Err(
                HostError::Unsupported
                | HostError::Refused(HostRefusal::NotShared | HostRefusal::Unsupported),
            ) => Some(Vec::new()),
            Err(_) => None,
        };
        Self {
            online,
            profiles: profiles.filter(|_| exports.is_ok()),
            exports: exports.ok(),
        }
    }
}

/// The command with which the owner allows writing on the host itself. Values
/// that are not known here are placeholders.
struct WriteCommand {
    /// `None`: only the host knows it.
    state_dir: Option<String>,
    source: String,
    owner_root: bool,
    /// Learned from the host, so it may become known later.
    tenant: Box<dyn Fn() -> Option<String> + Send + Sync>,
    /// `None`: only the host knows how it calls this computer.
    device: Option<String>,
    fingerprint: String,
}

/// One word for a POSIX shell.
fn quoted(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

impl WriteCommand {
    /// A sentence for the person. It never offers to run the command.
    fn advice(&self, export: &str) -> HostFail {
        let tenant = (self.tenant)();
        let exact = self.state_dir.is_some() && self.device.is_some() && tenant.is_some();
        let state_dir = match &self.state_dir {
            Some(state_dir) => quoted(state_dir),
            None => "<DIR>/cloud-files-v1".to_owned(),
        };
        let mut command = format!(
            "harw-cloud-files --state-dir {state_dir} --source {}",
            quoted(&self.source)
        );
        if self.owner_root {
            command.push_str(" --owner-root");
        }
        let tenant = tenant.map_or_else(|| "<TENANT>".to_owned(), |tenant| quoted(&tenant));
        let recipient = match &self.device {
            Some(device) => quoted(&format!("{device}={}", self.fingerprint)),
            None => format!("<DEVICE>={}", self.fingerprint),
        };
        command.push_str(&format!(
            " allow-write --export {} --tenant {tenant} --recipient {recipient}",
            quoted(export)
        ));
        let mut text = format!(
            "This export is read-only for this device. Nothing was changed. Only the owner can \
             allow writing, on the host itself: first the preview `{command}`, then the same \
             command with `--confirm`."
        );
        if !exact {
            text.push_str(
                " The words in angle brackets are not known here; `harw-cloud-files ... list` on \
                 that host shows them.",
            );
        }
        HostFail::Notice(text)
    }
}

#[derive(Default)]
struct Slots {
    browse: Option<Arc<Client>>,
    transfer: Option<Arc<Client>>,
    retired: bool,
}

/// One host as one caller may use it.
struct Host {
    /// The node id, which the tools use.
    id: String,
    /// The name in the transfers and command records. For this machine itself
    /// it also names the device whose right is used.
    key: String,
    name: String,
    /// Whether the enrolment is still the one that was shown. May read files.
    check: Check,
    /// What a failed check means.
    denied: HostError,
    /// Whether the host can be listed at all.
    present: Check,
    /// Whether commands can be started there.
    commands: bool,
    writing: WriteCommand,
    dial: Dial,
    slots: Mutex<Slots>,
    dialing: tokio::sync::Mutex<()>,
    facts: tokio::sync::Mutex<()>,
    last: Mutex<Option<(Instant, Facts)>>,
}

impl Host {
    fn new(
        id: String,
        name: String,
        check: Check,
        denied: HostError,
        writing: WriteCommand,
        dial: Dial,
    ) -> Self {
        Self {
            key: id.clone(),
            id,
            name,
            check,
            denied,
            present: Arc::new(|| true),
            commands: true,
            writing,
            dial,
            slots: Mutex::default(),
            dialing: tokio::sync::Mutex::default(),
            facts: tokio::sync::Mutex::default(),
            last: Mutex::default(),
        }
    }

    async fn checked(&self) -> Result<(), HostFail> {
        let check = Arc::clone(&self.check);
        match blocking(move || check()).await {
            Some(true) => Ok(()),
            _ => Err(self.denied.into()),
        }
    }

    /// Ends all connections of this enrolment for good.
    fn retire(&self) {
        let slots = {
            let mut slots = lock(&self.slots);
            slots.retired = true;
            (slots.browse.take(), slots.transfer.take())
        };
        for client in [slots.0, slots.1].into_iter().flatten() {
            client.retire();
        }
    }

    async fn opened(
        &self,
        slot: fn(&mut Slots) -> &mut Option<Arc<Client>>,
    ) -> Result<Arc<Client>, HostFail> {
        self.checked().await?;
        let _only_one = self.dialing.lock().await;
        let known = slot(&mut lock(&self.slots)).clone();
        if let Some(client) = known {
            return Ok(client);
        }
        let client = Arc::new((self.dial)().await?);
        let mut slots = lock(&self.slots);
        if slots.retired {
            return Err(HostError::Offline.into());
        }
        *slot(&mut slots) = Some(Arc::clone(&client));
        Ok(client)
    }

    /// The client for browsing, changes and commands. It dials on demand.
    async fn client(&self) -> Result<Arc<HostClient>, HostFail> {
        let client = self.opened(|slots| &mut slots.browse).await?;
        Ok(Arc::clone(&client.host))
    }

    /// A client of its own, so that a transfer never holds up a folder list.
    async fn transfer_client(&self) -> Result<Arc<Client>, HostFail> {
        self.opened(|slots| &mut slots.transfer).await
    }

    async fn facts(&self) -> Facts {
        let _only_one = self.facts.lock().await;
        let last = lock(&self.last).clone();
        if let Some((at, facts)) = last
            && at.elapsed() < FACTS_AGE
        {
            return facts;
        }
        let Ok(client) = self.client().await else {
            return Facts::default();
        };
        let exports = client.exports().await;
        let profiles = match &exports {
            Ok(_) => client.run_profiles().await,
            Err(error) => Err(*error),
        };
        let facts = Facts::of(exports, profiles);
        *lock(&self.last) = Some((Instant::now(), facts.clone()));
        facts
    }

    /// The profile as it was shown last. `None` if it is not known now.
    fn profile(&self, id: &str) -> Option<RunProfile> {
        let last = lock(&self.last);
        let (_, facts) = last.as_ref()?;
        facts
            .profiles
            .as_ref()?
            .iter()
            .find(|profile| profile.id == id)
            .cloned()
    }

    /// Refuses what the host is known to refuse, before anything is stored.
    fn require_writable(&self, export: &str) -> Result<(), HostFail> {
        let mut last = lock(&self.last);
        let read_only = last
            .as_ref()
            .and_then(|(_, facts)| facts.exports.as_ref())
            .and_then(|exports| exports.iter().find(|known| known.id == export))
            .is_some_and(|known| !known.writable);
        if !read_only {
            return Ok(());
        }
        // The owner may allow it now, so the next look is a new one.
        *last = None;
        drop(last);
        Err(self.writing.advice(export))
    }
}

// --- The private store ---------------------------------------------------

/// Where the hosts of the active profile come from.
trait Directory: Send + Sync {
    /// All hosts, without dialing. An unchanged host is the same [`Arc`].
    fn load<'a>(
        &'a self,
        keys: &'a Arc<SealedFilesHome>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Arc<Host>>, HostFail>> + Send + 'a>>;

    /// Whether the last load still holds. May read files.
    fn current(&self) -> bool;
}

#[derive(Clone)]
struct Work {
    store: Arc<TransferStore>,
    engine: Arc<TransferEngine>,
}

/// The private directory of one profile.
struct Disk {
    dir: PathBuf,
    keys: Arc<SealedFilesHome>,
    hosts: Arc<TransferHosts>,
    work: Mutex<Work>,
    reopening: Mutex<()>,
    /// Held during a change of the list of started jobs.
    started: Mutex<()>,
}

fn store_fail(error: StoreError) -> HostFail {
    match error {
        StoreError::NoSpace => LocalError::NoSpace.into(),
        StoreError::ReadOnly => notice(OTHER_PROCESS),
        _ => notice(STORE_LOST),
    }
}

/// Every local place of a transfer. Only reading knows the attachments of a
/// chat; everything else belongs to the workspace.
struct Places;

impl LocalFiles for Places {
    fn check(&self, place: &str, rule: LocalRule, size: Option<u64>) -> Result<(), LocalError> {
        workspace::WorkspaceFiles.check(place, rule, size)
    }

    fn folder(&self, place: &str) -> Result<(), LocalError> {
        workspace::WorkspaceFiles.folder(place)
    }

    fn source(&self, place: &str) -> Result<Box<dyn Source>, LocalError> {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if place.starts_with(copies::ATTACHMENT) {
            return Ok(Box::new(copies::SealedSource::open(place)?));
        }
        workspace::WorkspaceFiles.source(place)
    }

    fn sink(&self, place: &str, rule: LocalRule) -> Result<Box<dyn Sink>, LocalError> {
        workspace::WorkspaceFiles.sink(place, rule)
    }
}

fn open_work(
    dir: &Path,
    keys: &Arc<SealedFilesHome>,
    hosts: &Arc<TransferHosts>,
) -> Result<Work, HostFail> {
    let wrap: Arc<dyn KeyWrap> = keys.clone();
    let store = Arc::new(TransferStore::open(&dir.join(TRANSFERS), wrap).map_err(store_fail)?);
    let options = EngineOptions {
        memory_bytes: TRANSFER_MEMORY,
    };
    let engine = TransferEngine::new(Arc::clone(&store), hosts.clone(), Arc::new(Places), options)?;
    Ok(Work {
        store,
        engine: Arc::new(engine),
    })
}

/// The file keys of one profile for commands that a person starts. It never
/// opens the transfers.
#[cfg(feature = "onion-operator-command-client")]
pub(crate) async fn sealed_home(state_dir: &Path) -> Result<Arc<SealedFilesHome>, String> {
    let dir = state_dir.join(DIRECTORY);
    tokio::task::spawn_blocking(move || {
        crate::session_serve::private_dir(&dir).map_err(|error| error.to_string())?;
        SealedFilesHome::open(&dir).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

impl Disk {
    /// Blocks.
    fn open(dir: &Path, hosts: Arc<TransferHosts>) -> Result<Self, HostFail> {
        crate::session_serve::private_dir(dir).map_err(|_| notice(STORE_LOST))?;
        let keys = SealedFilesHome::open(dir).map_err(|_| notice(STORE_LOST))?;
        Ok(Self {
            work: Mutex::new(open_work(dir, &keys, &hosts)?),
            dir: dir.to_owned(),
            keys,
            hosts,
            reopening: Mutex::default(),
            started: Mutex::default(),
        })
    }

    fn work(&self) -> Work {
        lock(&self.work).clone()
    }

    /// Takes over the store if the process that held it has ended. Blocks.
    fn reopen(&self) -> Result<Work, HostFail> {
        let _only_one = lock(&self.reopening);
        let work = self.work();
        if work.store.is_writer() {
            return Ok(work);
        }
        let work = open_work(&self.dir, &self.keys, &self.hosts)?;
        if !work.store.is_writer() {
            return Err(notice(OTHER_PROCESS));
        }
        // Store and engine belong together.
        *lock(&self.work) = work.clone();
        Ok(work)
    }
}

/// What all chats of one profile in this process share.
struct Hub {
    dir: PathBuf,
    directory: Arc<dyn Directory>,
    listed: tokio::sync::Mutex<Option<(Instant, Arc<Vec<Arc<Host>>>)>>,
    disk: tokio::sync::OnceCell<Arc<Disk>>,
    transfers: Arc<TransferHosts>,
    /// Held by the task that runs the transfers.
    runner: tokio::sync::Mutex<()>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    own: Mutex<Option<Arc<OwnMachine>>>,
}

/// A second hub on one directory would only see a store in use.
static HUBS: Mutex<BTreeMap<PathBuf, Arc<Hub>>> = Mutex::new(BTreeMap::new());

/// Whether something can go on by itself.
fn is_pending(state: TransferState) -> bool {
    match state {
        TransferState::Queued
        | TransferState::Running
        | TransferState::WaitingNetwork
        | TransferState::Checking
        | TransferState::Saving => true,
        TransferState::WaitingUnlock
        | TransferState::Paused
        | TransferState::Done
        | TransferState::Failed(_) => false,
    }
}

impl Hub {
    fn new(dir: PathBuf, directory: Arc<dyn Directory>) -> Self {
        Self {
            dir,
            directory,
            listed: tokio::sync::Mutex::default(),
            disk: tokio::sync::OnceCell::new(),
            transfers: Arc::default(),
            runner: tokio::sync::Mutex::default(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            own: Mutex::default(),
        }
    }

    /// The hub of the active profile. No disk access beyond its name.
    fn of(home: &Path) -> Result<Arc<Self>, String> {
        let profile = harw_home::active_profile_name(home);
        let dir = crate::session_serve_remote::remote_state_dir_for_profile(home, &profile)?
            .join(DIRECTORY);
        let mut hubs = lock(&HUBS);
        if let Some(hub) = hubs.get(&dir) {
            return Ok(Arc::clone(hub));
        }
        let directory = Arc::new(remote::Enrolled::new(home.to_owned(), profile));
        let hub = Arc::new(Self::new(dir.clone(), directory));
        hubs.insert(dir, Arc::clone(&hub));
        Ok(hub)
    }

    /// Opens keys and transfers at the first use and lets unfinished transfers
    /// go on.
    async fn disk(self: &Arc<Self>) -> Result<Arc<Disk>, HostFail> {
        self.disk
            .get_or_try_init(|| async {
                let (dir, hosts) = (self.dir.clone(), Arc::clone(&self.transfers));
                let disk = blocking(move || Disk::open(&dir, hosts))
                    .await
                    .unwrap_or_else(|| Err(notice(STORE_LOST)))?;
                self.run_transfers();
                Ok(Arc::new(disk))
            })
            .await
            .cloned()
    }

    /// Store and engine of this process, or the notice that another one has
    /// them.
    async fn writer(self: &Arc<Self>) -> Result<(Arc<Disk>, Work), HostFail> {
        let disk = self.disk().await?;
        let work = disk.work();
        if work.store.is_writer() {
            return Ok((disk, work));
        }
        let again = Arc::clone(&disk);
        let work = blocking(move || again.reopen())
            .await
            .unwrap_or_else(|| Err(notice(STORE_LOST)))?;
        self.run_transfers();
        Ok((disk, work))
    }

    /// The enrolled hosts. It dials nothing.
    async fn list(self: &Arc<Self>) -> Result<Arc<Vec<Arc<Host>>>, HostFail> {
        let disk = self.disk().await?;
        let mut listed = self.listed.lock().await;
        if let Some((at, hosts)) = listed.as_ref()
            && at.elapsed() < LIST_AGE
        {
            let directory = Arc::clone(&self.directory);
            if blocking(move || directory.current()).await == Some(true) {
                return Ok(Arc::clone(hosts));
            }
        }
        let hosts = Arc::new(self.directory.load(&disk.keys).await?);
        if let Some((_, old)) = listed.take() {
            for old in old.iter() {
                if hosts.iter().any(|host| Arc::ptr_eq(host, old)) {
                    continue;
                }
                old.retire();
                if hosts.iter().any(|host| host.key == old.key) {
                    self.transfers.suspend(&old.key, CarrierError::Offline);
                } else {
                    self.transfers.forget(&old.key);
                }
            }
        }
        *listed = Some((Instant::now(), Arc::clone(&hosts)));
        Ok(hosts)
    }

    /// Gives the transfers a client for one host. Whether it is a new one.
    async fn connect(&self, host: &Host) -> Result<bool, HostFail> {
        let client = host.transfer_client().await?;
        Ok(self.transfers.put(&host.key, client))
    }

    /// Gives the transfers a client for every host. Whether one of them is new;
    /// `None`: the hosts are not known now.
    async fn connect_all(self: &Arc<Self>) -> Option<bool> {
        let hosts = self.list().await.ok()?;
        let mut new = false;
        for host in hosts.iter() {
            match self.connect(host).await {
                Ok(changed) => new |= changed,
                Err(HostFail::Host(HostError::IdentityChanged)) => self
                    .transfers
                    .suspend(&host.key, CarrierError::IdentityChanged),
                Err(_) => self.transfers.suspend(&host.key, CarrierError::Offline),
            }
        }
        Some(new)
    }

    /// Runs what is not finished in the background. Without a runtime nothing
    /// happens; the next use starts it.
    fn run_transfers(self: &Arc<Self>) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let hub = Arc::clone(self);
            runtime.spawn(async move { hub.run_to_end().await });
        }
    }

    async fn run_to_end(self: Arc<Self>) {
        // A later call waits and then looks for what came meanwhile.
        let _only_one = self.runner.lock().await;
        loop {
            let Ok(disk) = self.disk().await else {
                return;
            };
            let Work { store, engine } = disk.work();
            let pending = jobs::transfers(&engine)
                .await
                .is_some_and(|views| views.iter().any(|view| is_pending(view.state)));
            if !store.is_writer() || !pending {
                return;
            }
            // With an unknown list every host would look removed.
            if self.connect_all().await.is_none() {
                sleep(LOOK_AGAIN).await;
                continue;
            }
            let run = engine.run();
            tokio::pin!(run);
            let end = loop {
                tokio::select! {
                    end = &mut run => break end,
                    () = sleep(LOOK_AGAIN) => {
                        // A host may be reachable again or enrolled anew.
                        if self.connect_all().await == Some(true) {
                            engine.network_available();
                        }
                    }
                }
            };
            if end.is_err() {
                tracing::debug!("the transfers of the hosts stopped");
                return;
            }
            jobs::remove_old(&engine).await;
            sleep(Duration::from_secs(1)).await;
        }
    }
}

// --- Entries for the composition -----------------------------------------

/// Whether an alias with a protected route and a pinned key exists.
fn has_host(home: &Path) -> Result<bool, String> {
    let aliases = crate::attach_cmd::hosted::enrolled_aliases()?;
    if aliases.is_empty() {
        return Ok(false);
    }
    let profile = harw_home::active_profile_name(home);
    let dir = crate::session_serve_remote::remote_state_dir_for_profile(home, &profile)?;
    let pins = crate::session_serve_remote::read_private_peer_pins(&dir)?;
    let known = crate::session_listener::peer_key_fingerprints(&pins);
    Ok(aliases.iter().any(|(node, _)| known.contains_key(node)))
}

/// Mounts the tools on a normal chat of this computer. `None` without an
/// enrolled host. It uses no network.
pub(crate) fn contributor(home: &Path) -> Option<Arc<dyn AssemblyContributor>> {
    match has_host(home).and_then(|found| found.then(|| Hub::of(home)).transpose()) {
        Ok(hub) => hub.map(|hub| {
            Arc::new(HostTools {
                hub,
                home: home.to_owned(),
            }) as Arc<dyn AssemblyContributor>
        }),
        Err(_) => {
            tracing::warn!("the tools for enrolled hosts are not available: enrolment unusable");
            None
        }
    }
}

struct HostTools {
    hub: Arc<Hub>,
    /// Holds the language of the user.
    home: PathBuf,
}

impl AssemblyContributor for HostTools {
    fn contribute(
        &self,
        _inputs: &AssemblyInputs<'_>,
        parts: &mut AssemblyParts,
    ) -> RuntimeResult<()> {
        // Read for each question, because the user can change it meanwhile.
        let language = |home: &Path| crate::onboarding::setup_language(home).unwrap_or_default();
        let home = self.home.clone();
        let files = confirming(
            Arc::new(Files::local(Arc::clone(&self.hub))),
            Arc::new(move |context, proposal| {
                let review = HostReview {
                    question: expression_question(proposal),
                    places: EditPlaces::Single,
                };
                // The same function made the text of the window.
                let text = question_text(language(&home), &review, None);
                if take_shown_line(context.session_id(), &text) {
                    Confirmation::Confirmed
                } else {
                    Confirmation::NoPerson
                }
            }),
        );
        let home = self.home.clone();
        let provider = HostToolProvider::new(files)
            .with_note(NOTE)
            .with_question(Arc::new(move |review, call| {
                question_text(language(&home), review, Some(call))
            }));
        let registry = std::mem::take(&mut parts.registry);
        parts.registry = registry.tool_provider(Arc::new(provider));
        self.hub.resume();
        Ok(())
    }
}

fn action_name(language: UiLanguage, action: HostAction) -> &'static str {
    let (key, english) = match action {
        HostAction::EditFile => ("uia_chat_confirm.edit_file", "Change a file"),
        HostAction::CreateFile => ("uia_chat_confirm.create_file", "Create a file"),
        HostAction::CreateFolder => ("uia_chat_confirm.create_folder", "Create a folder"),
        HostAction::Rename => ("uia_chat_confirm.rename", "Rename"),
        HostAction::Move => ("uia_chat_confirm.move", "Move"),
        HostAction::Delete => ("uia_chat_confirm.delete", "Move to the trash"),
        HostAction::Restore => ("uia_chat_confirm.restore", "Restore from the trash"),
        HostAction::Purge => ("uia_chat_confirm.purge", "Delete for good"),
        HostAction::Copy => ("uia_chat_confirm.copy", "Copy"),
        HostAction::Run => ("uia_chat_confirm.run", "Run a command"),
    };
    tr_for(language, key, english)
}

/// Everything that a person needs to decide about this call, one fact in each
/// line and with the words of the personal chat. Only what a copy does with a
/// taken name comes from `call`, so the text of a command needs none.
fn question_text(language: UiLanguage, review: &HostReview, call: Option<&ToolCall>) -> String {
    let question = &review.question;
    let say = |key, english| tr_for(language, key, english);
    let mut lines = Vec::new();
    let mut row = |label: &str, value: Option<&str>| {
        lines.extend(value.map(|value| format!("{label}: {value}")));
    };
    row(
        say("uia_chat_confirm.action", "Action"),
        Some(action_name(language, question.action)),
    );
    let named = |name: &str, id: &str| format!("{name} (ID {id})");
    let host = match (&question.host, &question.host_id) {
        (Some(name), Some(id)) => Some(named(name, id)),
        (name, id) => name.clone().or_else(|| id.clone()),
    };
    row(say("uia_chat_confirm.host", "Host"), host.as_deref());
    // The names of both hosts of a copy differ, so each place says its own.
    let export = |place: &QuestionPlace| match &place.kind {
        PlaceKind::Host { name, id, export } => Some(format!("{export} @ {}", named(name, id))),
        PlaceKind::Workspace | PlaceKind::Attachment => None,
    };
    if let Some(place) = &question.path {
        row(
            say("uia_chat_confirm.export", "Shared folder"),
            export(place).as_deref(),
        );
        row(say("uia_chat_confirm.path", "Path"), Some(&place.path));
    }
    if let Some(place) = &question.target {
        row(
            say(
                "uia_chat_confirm.target_export",
                "Shared folder of the target",
            ),
            export(place).as_deref(),
        );
        row(say("uia_chat_confirm.target", "Target"), Some(&place.path));
    }
    row(
        say("uia_chat_confirm.account", "Account"),
        question.account.as_deref(),
    );
    row(
        say("uia_chat_confirm.profile", "Profile"),
        question.profile.as_deref(),
    );
    row(
        say("uia_chat_confirm.folder", "Folder"),
        question.folder.as_deref(),
    );
    row(
        say("uia_chat_confirm.command", "Command"),
        question.command.as_deref(),
    );
    match review.places {
        EditPlaces::Single => {}
        EditPlaces::All(count) => lines.push(tr_args_for(
            language,
            "uia_chat_confirm.all_places",
            "Every occurrence is replaced: {count}",
            &[("count", &count.to_string())],
        )),
        EditPlaces::AllUnknown => lines.push(
            say(
                "uia_chat_confirm.all_unknown",
                "Every occurrence is replaced. How many there are is not known.",
            )
            .to_owned(),
        ),
    }
    let if_taken = call
        .filter(|call| call.name.as_str() == HOSTS_COPY_TOOL)
        .and_then(|call| call.arguments.get("if_exists")?.as_str());
    let notes = [
        question.replaces.then_some((
            "uia_chat_confirm.replaces",
            "This replaces what is at the target.",
        )),
        question.include_hidden.then_some((
            "uia_chat_confirm.include_hidden",
            "This also deletes hidden entries that this device cannot see.",
        )),
        question
            .permanent
            .then_some(("uia_chat_confirm.permanent", "This cannot be undone.")),
        match if_taken {
            Some("skip") => Some((
                "uia_chat_confirm.if_skip",
                "Anything whose name is already taken at the target is not copied.",
            )),
            Some("keep_both") => Some((
                "uia_chat_confirm.if_keep_both",
                "If a name is already taken at the target, the copy gets another name.",
            )),
            _ => None,
        },
    ];
    let notes = notes.into_iter().flatten();
    lines.extend(notes.map(|(key, english)| say(key, english).to_owned()));
    if let Some(changes) = &question.changes {
        lines.push(tr_args_for(
            language,
            "uia_chat_confirm.changes",
            "Changed lines (+{added}, -{removed})",
            &[
                ("added", &changes.added.to_string()),
                ("removed", &changes.removed.to_string()),
            ],
        ));
        if changes.shortened {
            lines.push(
                say(
                    "uia_chat_confirm.cut",
                    "The change is too large to be shown completely. Only its beginning follows.",
                )
                .to_owned(),
            );
        }
        lines.push(shown_diff(changes));
    }
    lines.join("\n")
}

impl Hub {
    /// Lets the transfers of an earlier process go on. Without any it creates
    /// nothing.
    fn resume(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Only a run that can reach the hosts may take the store.
        if runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return;
        }
        let hub = Arc::clone(self);
        runtime.spawn(async move {
            let transfers = hub.dir.join(TRANSFERS);
            if blocking(move || transfers.is_dir()).await == Some(true) {
                // The first use runs them.
                let _ = hub.disk().await;
            }
        });
    }
}

/// Continues unfinished transfers after a start of the gateway. Call it inside
/// the runtime.
#[allow(dead_code)] // The gateway calls it only in the builds that have one.
pub(crate) fn resume_at_start(home: &Path) {
    if let Ok(hub) = Hub::of(home) {
        hub.resume();
    }
}

/// Lets messages of enrolled devices reach this machine itself. The gateway
/// calls it once its publisher is mounted.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn install_own_machine(home: &Path, own: OwnMachine) {
    if let Ok(hub) = Hub::of(home) {
        *lock(&hub.own) = Some(Arc::new(own));
    }
}

/// The hosts for one message of an enrolled device: the enrolled ones with the
/// right of this computer, and this machine itself with the right of `sender`.
/// Of the attachments only `attached` can be copied. `None` if the profile
/// cannot be used.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn for_sender(
    home: &Path,
    sender: Sender,
    attached: Option<AttachedFile>,
) -> Option<Arc<dyn HostFiles>> {
    let hub = Hub::of(home).ok()?;
    Some(Arc::new(Files {
        attached,
        ..Files::of_sender(hub, sender)
    }))
}

/// What the tool descriptions say about the rights behind [`for_sender`].
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn sender_note() -> String {
    format!("{NOTE} {SENDER_NOTE}")
}

// --- The tools -----------------------------------------------------------

/// The hosts as one caller sees them.
struct Files {
    hub: Arc<Hub>,
    /// Whose jobs are shown.
    scope: String,
    /// This machine itself, with the right of the device that sent the message.
    own: Option<Arc<Host>>,
    /// The one attachment of the personal chat that this call may copy.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    attached: Option<AttachedFile>,
}

impl Files {
    /// A chat at this computer. This machine itself is not among the hosts.
    fn local(hub: Arc<Hub>) -> Self {
        Self {
            hub,
            scope: LOCAL_SCOPE.to_owned(),
            own: None,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            attached: None,
        }
    }

    /// The enrolled hosts. An alias of this machine is left out if a device
    /// asks, because its own right counts here and not that of this computer.
    async fn enrolled(&self) -> Result<Vec<Arc<Host>>, HostFail> {
        let hosts = self.hub.list().await?;
        let own = self.own.as_ref().map(|own| own.id.as_str());
        Ok(hosts
            .iter()
            .filter(|host| Some(host.id.as_str()) != own)
            .cloned()
            .collect())
    }

    fn own(&self) -> Option<&Arc<Host>> {
        self.own.as_ref().filter(|own| (own.present)())
    }

    /// The first step of every call for one host. `named` is its id or key.
    async fn selected(&self, named: impl Fn(&Host) -> bool) -> Result<Arc<Host>, HostFail> {
        let own = self.own().filter(|own| named(own)).cloned();
        let host = match own {
            Some(own) => own,
            None => self
                .enrolled()
                .await?
                .into_iter()
                .find(|host| named(host))
                .ok_or_else(|| notice(HOST_GONE))?,
        };
        host.checked().await?;
        Ok(host)
    }

    async fn host(&self, id: &str) -> Result<Arc<Host>, HostFail> {
        self.selected(|host| host.id == id).await
    }

    async fn entries(&self) -> Result<Vec<HostEntry>, HostFail> {
        let own = self.own().cloned();
        let enrolled = match self.enrolled().await {
            Ok(hosts) => hosts,
            Err(error) if own.is_none() => return Err(error),
            Err(_) => {
                tracing::warn!("only this machine is available: the enrolled hosts are unusable");
                Vec::new()
            }
        };
        let hosts: Vec<Arc<Host>> = own.into_iter().chain(enrolled).collect();
        if hosts.is_empty() {
            return Err(notice(NO_HOST));
        }
        let deadline = tokio::time::Instant::now() + HOSTS_WAIT;
        let questions: Vec<_> = hosts
            .into_iter()
            .map(|host| {
                let asked = Arc::clone(&host);
                (host, tokio::spawn(async move { asked.facts().await }))
            })
            .collect();
        let mut entries = Vec::with_capacity(questions.len());
        for (host, question) in questions {
            // A question that takes longer goes on for the next call.
            let facts = timeout_at(deadline, question)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            entries.push(HostEntry {
                id: host.id.clone(),
                name: host.name.clone(),
                online: facts.online,
                exports: facts.exports,
                profiles: facts.profiles,
            });
        }
        Ok(entries)
    }

    async fn changed(&self, host: &str, change: &Change) -> Result<ChangeResult, HostFail> {
        let host = self.host(host).await?;
        host.require_writable(&change.origin.export)?;
        let client = host.client().await?;
        client.change(change).await.map_err(|error| match error {
            HostError::Refused(HostRefusal::NotWritable) => {
                host.writing.advice(&change.origin.export)
            }
            error => error.into(),
        })
    }
}

impl HostFiles for Files {
    fn hosts(&self) -> HostFuture<'_, Vec<HostEntry>> {
        Box::pin(self.entries())
    }

    fn find<'a>(&'a self, host: &'a str, query: &'a HostQuery) -> HostFuture<'a, SearchResult> {
        Box::pin(async move {
            let client = self.host(host).await?.client().await?;
            let (path, name, text) = (&query.path, &query.name, &query.text);
            Ok(client
                .search(
                    &query.export,
                    path.as_deref(),
                    name.as_deref(),
                    text.as_deref(),
                )
                .await?)
        })
    }

    fn stat<'a>(&'a self, host: &'a str, origin: &'a FileOrigin) -> HostFuture<'a, FileRow> {
        Box::pin(async move {
            let client = self.host(host).await?.client().await?;
            Ok(client.stat(origin).await?)
        })
    }

    fn read_text<'a>(
        &'a self,
        host: &'a str,
        origin: &'a FileOrigin,
        offset: u64,
    ) -> HostFuture<'a, TextPiece> {
        Box::pin(async move {
            let client = self.host(host).await?.client().await?;
            Ok(client.read_text(origin, offset).await?)
        })
    }

    fn change<'a>(&'a self, host: &'a str, change: &'a Change) -> HostFuture<'a, ChangeResult> {
        Box::pin(self.changed(host, change))
    }

    fn copy<'a>(
        &'a self,
        _context: &'a ToolExecutionContext,
        order: CopyOrder,
    ) -> HostFuture<'a, String> {
        Box::pin(self.start_copy(order))
    }

    fn run<'a>(&'a self, host: &'a str, order: RunOrder) -> HostFuture<'a, String> {
        Box::pin(self.start_command(host, order))
    }

    fn status<'a>(
        &'a self,
        id: Option<&'a str>,
        stdout_from: u64,
        stderr_from: u64,
    ) -> HostFuture<'a, Vec<HostJob>> {
        Box::pin(self.jobs(id, stdout_from, stderr_from))
    }
}

/// A failed engine call. Another process may have taken the store meanwhile.
fn engine_fail(error: EngineError) -> HostFail {
    match error {
        EngineError::ReadOnly => notice(OTHER_PROCESS),
        error => error.into(),
    }
}

#[cfg(test)]
mod question_tests {
    use harw_sealed_files::change::preview;
    use harw_tool_hosts::{HostQuestion, ShellProposal};
    use harw_types::ToolCallId;
    use serde_json::json;

    use super::*;

    fn run() -> HostQuestion {
        expression_question(&ShellProposal {
            host_id: "h1".to_owned(),
            host_name: "server".to_owned(),
            account: "worker".to_owned(),
            profile: "shell".to_owned(),
            folder: "/srv".to_owned(),
            line: "echo one\nPath: b\u{202e}".to_owned(),
        })
    }

    #[test]
    fn a_command_has_the_same_text_in_the_window_and_at_its_start() {
        let review = HostReview {
            question: run(),
            places: EditPlaces::Single,
        };
        let call = ToolCall {
            id: ToolCallId::new(),
            name: harw_tools::ToolName::new("hosts.run"),
            arguments: json!({"line": "echo one", "if_exists": "skip"}),
        };
        for language in [UiLanguage::English, UiLanguage::German] {
            assert_eq!(
                question_text(language, &review, Some(&call)),
                question_text(language, &review, None)
            );
        }
        assert_eq!(
            question_text(UiLanguage::English, &review, None),
            "Action: Run a command\nHost: server (ID h1)\nAccount: worker\nProfile: shell\n\
             Folder: /srv\nCommand: echo one\\u{000a}Path: b\\u{202e}"
        );
    }

    #[test]
    fn an_edit_shows_its_places_and_says_what_is_missing() {
        let text = |question: &HostQuestion, places| {
            let review = HostReview {
                question: question.clone(),
                places,
            };
            question_text(UiLanguage::English, &review, None)
        };
        let mut question = HostQuestion {
            action: HostAction::EditFile,
            command: None,
            changes: Some(preview("a\n", "b\n")),
            ..run()
        };
        let all = text(&question, EditPlaces::All(12));
        assert!(all.contains("Every occurrence is replaced: 12"));
        assert!(all.ends_with("Changed lines (+1, -1)\n@@ -1 +1 @@\n-a\n+b"));
        assert!(!all.contains("Only its beginning follows"));
        let unknown = text(&question, EditPlaces::AllUnknown);
        assert!(unknown.contains("How many there are is not known."));
        assert!(!text(&question, EditPlaces::Single).contains("Every occurrence"));

        if let Some(changes) = &mut question.changes {
            changes.shortened = true;
        }
        let cut = text(&question, EditPlaces::Single);
        assert!(cut.contains("Only its beginning follows.\n@@ -1"));
    }
}
