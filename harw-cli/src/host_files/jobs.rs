//! Commands, and the state of commands and transfers.
//!
//! A command is stored before it is sent and sent once. Its record goes only
//! when it certainly did not start. Each job belongs to the scope that started
//! it; the jobs of another one do not exist for the caller.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_private_regular, open_nofollow, write_atomic,
};
use harw_protocol::cloud_files_v2::{HostRefusal, RunCommand, RunProfile};
use harw_protocol::operator_command::{CommandSpec, ExpressionProfile, Receipt};
use harw_sealed_files::client::{HostError, RunOutput};
use harw_sealed_files::store::{
    CommandRecord, KeyWrap as _, StoreError, StoredCommand, TransferStore, WrapError,
};
use harw_sealed_files::transfer::{TransferEngine, TransferState, TransferView};
use harw_tool_hosts::{HostCommand, HostFail, HostJob, RunOrder};
use harw_types::NodeId;
use serde::{Deserialize, Serialize};
use tokio::time::timeout_at;

use super::{
    Disk, Files, HOSTS_WAIT, STORE_LOST, Work, blocking, lock, notice, now_ms, store_fail,
};

const STARTED_FILE: &str = "started";
/// Far above what the largest number of jobs and commands needs.
const STARTED_LIMIT: u64 = 4 * 1024 * 1024;
const MAX_JOBS_SHOWN: usize = 20;
const KEPT_TRANSFERS: usize = 200;
/// Of a full store. Older ones make room after [`COMMAND_KEEP`].
const KEPT_COMMANDS: usize = 500;
const COMMAND_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

const NO_COMMANDS: &str = "Commands on this machine are not available here. Nothing was started.";
const TOO_MANY_COMMANDS: &str = "This computer holds the records of too many commands. No command \
                                 was started by this call. Records older than 30 days make room \
                                 by themselves.";
const RECORD_UNREADABLE: &str = "The record of this command cannot be read now. It may have run. \
                                 Never start it again; ask for its state later.";
const JOBS_UNKNOWN: &str = "The state of started commands and transfers is not known now. Do not \
                            start them again; ask later.";

fn random_id() -> Result<String, HostFail> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| notice(STORE_LOST))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

// --- Whose job it is -----------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    id: String,
    scope: String,
}

fn read_sealed(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match open_nofollow(path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    ensure_private_regular(&file)?;
    let mut bytes = Vec::new();
    file.take(STARTED_LIMIT).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

impl Disk {
    /// Oldest first. Blocks.
    fn read_started(&self) -> Result<Vec<Started>, StoreError> {
        let Some(sealed) = read_sealed(&self.dir.join(STARTED_FILE))? else {
            return Ok(Vec::new());
        };
        let clear = self.keys.unwrap(&sealed)?;
        serde_json::from_slice(&clear).map_err(|_| StoreError::Damaged)
    }

    /// Blocks. Drops the entries whose transfer or command no longer exists. A
    /// command is stored under the same lock, so that another call cannot drop
    /// its entry before it exists.
    fn add_started(
        &self,
        work: &Work,
        entry: Started,
        command: Option<&CommandRecord>,
    ) -> Result<(), StoreError> {
        let _only_one = lock(&self.started);
        let mut started = match self.read_started() {
            // Nobody can read it again, so its jobs stay hidden from everybody.
            Err(StoreError::Damaged | StoreError::Wrap(WrapError::Lost)) => Vec::new(),
            read => read?,
        };
        let mut present: HashSet<String> =
            work.engine.list().into_iter().map(|view| view.id).collect();
        present.extend(work.store.commands()?.iter().map(command_id));
        started.retain(|known| present.contains(&known.id) && known.id != entry.id);
        started.push(entry);
        let clear = serde_json::to_vec(&started).map_err(|_| StoreError::Damaged)?;
        let sealed = self.keys.wrap(&clear)?;
        let path = self.dir.join(STARTED_FILE);
        write_atomic(&path, &sealed, AtomicWriteOptions::private())?;
        match command {
            Some(record) => record_command(&work.store, record),
            None => Ok(()),
        }
    }

    /// Writes down whose transfer this is.
    pub(super) async fn remember(
        self: &Arc<Self>,
        work: &Work,
        scope: &str,
        id: &str,
    ) -> Result<(), HostFail> {
        let entry = Started {
            id: id.to_owned(),
            scope: scope.to_owned(),
        };
        let (disk, work) = (Arc::clone(self), work.clone());
        blocking(move || disk.add_started(&work, entry, None))
            .await
            .unwrap_or(Err(StoreError::Io(io::ErrorKind::Other)))
            .map_err(store_fail)
    }

    /// Stores a command and whose it is, before it is sent.
    async fn record(
        self: &Arc<Self>,
        work: &Work,
        scope: &str,
        record: CommandRecord,
    ) -> Result<(), HostFail> {
        let entry = Started {
            id: record.receipt.request_id.clone(),
            scope: scope.to_owned(),
        };
        let (disk, work) = (Arc::clone(self), work.clone());
        blocking(move || disk.add_started(&work, entry, Some(&record)))
            .await
            .unwrap_or(Err(StoreError::Io(io::ErrorKind::Other)))
            .map_err(|error| match error {
                StoreError::TooMany => notice(TOO_MANY_COMMANDS),
                error => store_fail(error),
            })
    }

    /// The ids of one scope, oldest first.
    async fn started(self: &Arc<Self>, scope: &str) -> Result<Vec<String>, HostFail> {
        let disk = Arc::clone(self);
        let started = blocking(move || disk.read_started())
            .await
            .and_then(Result::ok)
            .ok_or_else(|| notice(JOBS_UNKNOWN))?;
        Ok(started
            .into_iter()
            .filter(|known| known.scope == scope)
            .map(|known| known.id)
            .collect())
    }

    async fn commands(self: &Arc<Self>) -> Result<BTreeMap<String, StoredCommand>, HostFail> {
        let store = self.work().store;
        let commands = blocking(move || store.commands())
            .await
            .and_then(Result::ok)
            .ok_or_else(|| notice(JOBS_UNKNOWN))?;
        Ok(commands
            .into_iter()
            .map(|command| (command_id(&command), command))
            .collect())
    }
}

fn command_id(command: &StoredCommand) -> String {
    match command {
        StoredCommand::Readable(record) => record.receipt.request_id.clone(),
        StoredCommand::Unreadable { request_id, .. } => request_id.clone(),
    }
}

// --- Transfers -----------------------------------------------------------

/// All transfers in the order of their start. `None`: not known now.
pub(super) async fn transfers(engine: &Arc<TransferEngine>) -> Option<Vec<TransferView>> {
    let engine = Arc::clone(engine);
    blocking(move || engine.list()).await
}

/// Removes finished transfers from the list, except the newest ones. All others
/// stay, whatever became of them.
pub(super) async fn remove_old(engine: &Arc<TransferEngine>) {
    let Some(views) = transfers(engine).await else {
        return;
    };
    let done = views
        .into_iter()
        .rev()
        .filter(|view| view.state == TransferState::Done)
        .skip(KEPT_TRANSFERS);
    for view in done {
        // What cannot be removed now is removed after the next run.
        let _ = engine.cancel(&view.id).await;
    }
}

// --- Commands ------------------------------------------------------------

/// The digest that the host computes for the same command, and what is sent.
/// `host` is the node id.
fn prepared(
    host: &str,
    profile: RunProfile,
    folder: &str,
    command: HostCommand,
) -> Result<([u8; 32], RunCommand), HostError> {
    let node = NodeId::try_from_str(host).map_err(|_| HostError::Invalid)?;
    let folder = folder.to_owned();
    match command {
        HostCommand::Fixed(argv) => {
            let spec = CommandSpec {
                node,
                profile: profile.id,
                cwd: folder,
                argv: argv.clone(),
            };
            let digest = spec.digest().map_err(|_| HostError::Invalid)?;
            Ok((digest, RunCommand::Argv { argv }))
        }
        HostCommand::Shell(line) => {
            let line = line.line().to_owned();
            let digest = shell_digest(node, profile, folder, line.clone())?;
            Ok((digest, RunCommand::Shell { line }))
        }
    }
}

fn shell_digest(
    node: NodeId,
    profile: RunProfile,
    folder: String,
    line: String,
) -> Result<[u8; 32], HostError> {
    // An older host does not name it, and without it the digest cannot be right.
    let interpreter = profile.interpreter.ok_or(HostError::Unsupported)?;
    ExpressionProfile {
        id: profile.id,
        account: profile.account,
        cwds: profile.folders,
        interpreter,
    }
    .spec(node, folder, line)
    .and_then(|spec| spec.digest())
    .map_err(|_| HostError::Invalid)
}

/// The ids of old commands that make room for a new one. What cannot be read is
/// never among them, because its age and its host are not known.
fn outdated(commands: Vec<StoredCommand>, now_ms: u64) -> Vec<String> {
    let mut readable: Vec<CommandRecord> = commands
        .into_iter()
        .filter_map(|command| match command {
            StoredCommand::Readable(record) => Some(record),
            StoredCommand::Unreadable { .. } => None,
        })
        .collect();
    readable.sort_by_key(|record| std::cmp::Reverse(record.started_ms));
    readable
        .into_iter()
        .skip(KEPT_COMMANDS)
        .filter(|record| {
            let age = Duration::from_millis(now_ms.saturating_sub(record.started_ms));
            age > COMMAND_KEEP
        })
        .map(|record| record.receipt.request_id)
        .collect()
}

/// A full store first loses its old records. Nothing was sent yet, so storing
/// again is safe.
fn record_command(store: &TransferStore, record: &CommandRecord) -> Result<(), StoreError> {
    match store.put_command(record) {
        Err(StoreError::TooMany) => {
            for id in outdated(store.commands()?, record.started_ms) {
                store.remove_command(&id)?;
            }
            store.put_command(record)
        }
        stored => stored,
    }
}

/// Stores the record and only then sends the start, once. Its id is returned
/// whenever the command may have run.
pub(super) async fn launch(
    disk: &Arc<Disk>,
    work: &Work,
    scope: &str,
    record: CommandRecord,
    send: impl Future<Output = Result<RunOutput, HostError>>,
) -> Result<String, HostFail> {
    let id = record.receipt.request_id.clone();
    disk.record(work, scope, record).await?;
    match send.await {
        Ok(_)
        | Err(
            HostError::Unanswered
            | HostError::Protocol
            | HostError::Refused(HostRefusal::OutcomeUnknown),
        ) => Ok(id),
        // Certainly not started.
        Err(error) => {
            let store = Arc::clone(&work.store);
            let _ = blocking(move || store.remove_command(&id)).await;
            Err(error.into())
        }
    }
}

impl Files {
    pub(super) async fn start_command(
        &self,
        host: &str,
        order: RunOrder,
    ) -> Result<String, HostFail> {
        let host = self.host(host).await?;
        if !host.commands {
            return Err(notice(NO_COMMANDS));
        }
        let RunOrder {
            profile: id,
            folder,
            command,
        } = order;
        let profile = host.profile(&id).ok_or(HostError::Offline)?;
        let (digest, command) = prepared(&host.id, profile, &folder, command)?;
        // An unreachable host is found out before there is anything to record.
        let client = host.client().await?;
        client.open().await?;
        let (disk, work) = self.hub.writer().await?;
        let receipt = Receipt {
            request_id: random_id()?,
            digest,
        };
        let record = CommandRecord {
            host: host.key.clone(),
            receipt: receipt.clone(),
            profile: id.clone(),
            folder: folder.clone(),
            started_ms: now_ms(),
        };
        let send = async {
            // Opening and storing may have taken a while.
            if host.checked().await.is_err() {
                return Err(host.denied);
            }
            client.run_start(&receipt, &id, &folder, command).await
        };
        launch(&disk, &work, &self.scope, record, send).await
    }

    async fn command_output(
        &self,
        record: CommandRecord,
        stdout_from: u64,
        stderr_from: u64,
    ) -> Result<HostJob, HostFail> {
        let host = self.selected(|host| host.key == record.host).await?;
        let output = host
            .client()
            .await?
            .run_status(&record.receipt, stdout_from, stderr_from)
            .await?;
        Ok(HostJob::Command {
            id: record.receipt.request_id,
            host: host.id.clone(),
            output,
        })
    }

    pub(super) async fn jobs(
        &self,
        id: Option<&str>,
        stdout_from: u64,
        stderr_from: u64,
    ) -> Result<Vec<HostJob>, HostFail> {
        let disk = self.hub.disk().await?;
        let started = disk.started(&self.scope).await?;
        let Some(id) = id else {
            return self.recent(&disk, started).await;
        };
        if !started.iter().any(|known| known == id) {
            return Err(HostFail::UnknownJob);
        }
        match disk.commands().await?.remove(id) {
            Some(StoredCommand::Readable(record)) => {
                let job = self
                    .command_output(record, stdout_from, stderr_from)
                    .await?;
                return Ok(vec![job]);
            }
            Some(StoredCommand::Unreadable { .. }) => return Err(notice(RECORD_UNREADABLE)),
            None => {}
        }
        transfers(&disk.work().engine)
            .await
            .ok_or_else(|| notice(JOBS_UNKNOWN))?
            .into_iter()
            .find(|view| view.id == id)
            .map(|view| vec![HostJob::Transfer(view)])
            .ok_or(HostFail::UnknownJob)
    }

    /// The newest commands and transfers. A state that is not known now is never
    /// left out in silence.
    async fn recent(
        &self,
        disk: &Arc<Disk>,
        started: Vec<String>,
    ) -> Result<Vec<HostJob>, HostFail> {
        if started.is_empty() {
            return Ok(Vec::new());
        }
        let mut commands = disk.commands().await?;
        let transfers = transfers(&disk.work().engine)
            .await
            .ok_or_else(|| notice(JOBS_UNKNOWN))?;
        let mut unknown = Vec::new();
        let mut asked = Vec::new();
        for id in started.into_iter().rev() {
            if asked.len() + unknown.len() >= MAX_JOBS_SHOWN {
                break;
            }
            match commands.remove(&id) {
                Some(StoredCommand::Readable(record)) => {
                    let files = self.shared();
                    let question =
                        tokio::spawn(async move { files.command_output(record, 0, 0).await });
                    asked.push((id, Err(question)));
                }
                Some(StoredCommand::Unreadable { .. }) => unknown.push(id),
                // Neither: it was removed from the list.
                None => {
                    if let Some(view) = transfers.iter().find(|view| view.id == id) {
                        asked.push((id, Ok(view.clone())));
                    }
                }
            }
        }
        let deadline = tokio::time::Instant::now() + HOSTS_WAIT;
        let mut found = Vec::new();
        let mut readable = Vec::new();
        for (id, job) in asked {
            let job = match job {
                Ok(view) => Some(HostJob::Transfer(view)),
                Err(question) => timeout_at(deadline, question)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(Result::ok),
            };
            match job {
                Some(job) => {
                    found.push(job);
                    readable.push(id);
                }
                None => unknown.push(id),
            }
        }
        if unknown.is_empty() {
            return Ok(found);
        }
        let mut text = format!(
            "The state of these commands cannot be read now: {}. They may have run. Never start \
             them again; ask later.",
            unknown.join(", ")
        );
        if !readable.is_empty() {
            text.push_str(&format!(
                " Call hosts.status with one of these ids to read the others: {}.",
                readable.join(", ")
            ));
        }
        Err(HostFail::Notice(text))
    }

    /// The same view for a task of its own.
    fn shared(&self) -> Self {
        Self {
            hub: Arc::clone(&self.hub),
            scope: self.scope.clone(),
            own: self.own.clone(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            attached: self.attached.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_sealed_files::store::StoredCommand;

    use super::*;

    fn stored(number: u64, started_ms: u64) -> StoredCommand {
        StoredCommand::Readable(CommandRecord {
            host: "host".to_owned(),
            receipt: Receipt {
                request_id: format!("{number:032x}"),
                digest: [1; 32],
            },
            profile: "tools".to_owned(),
            folder: "work".to_owned(),
            started_ms,
        })
    }

    #[test]
    fn only_old_and_readable_records_make_room() {
        let keep = u64::try_from(COMMAND_KEEP.as_millis()).unwrap_or(u64::MAX);
        let now = keep * 3;
        let mut commands: Vec<_> = (0..KEPT_COMMANDS as u64)
            .map(|number| stored(number, now - number))
            .collect();
        commands.push(stored(9_000, now - keep + 1));
        commands.push(stored(9_001, now - keep - 1));
        commands.push(StoredCommand::Unreadable {
            request_id: format!("{:032x}", 9_002),
            error: StoreError::Damaged,
        });
        assert_eq!(outdated(commands, now), [format!("{:032x}", 9_001)]);
        assert!(outdated(vec![stored(1, 0)], now).is_empty());
    }

    #[test]
    fn ids_are_random_and_fit_a_receipt() -> Result<(), HostFail> {
        let (first, second) = (random_id()?, random_id()?);
        assert_ne!(first, second);
        let receipt = Receipt {
            request_id: first,
            digest: [1; 32],
        };
        assert!(receipt.is_valid());
        Ok(())
    }
}
