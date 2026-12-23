//! Local Owner transitions. The canonical store moves as a single volume.
//! A copied profile or an unreachable peer never authorizes a second writer.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Write},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use harw_fsutil::{
    EntryType, OpenMode, ensure_private_regular, entry_type_at, open_beneath, open_dir_at,
    open_nofollow, read_dir_names, same_file_at,
};
use harw_session_host::{
    HostError,
    record::RecordStore,
    uia_catalog::{LifecycleChange, PersonalUiaRecord, PersonalUiaState, PersonalUiaWorkIntake},
};
use harw_session_store::{PartId, TranscriptStore, list_sessions, part_sessions_root};

mod backup;
mod bundle;
mod handover;
use handover::TransferLease;
mod restore;
pub(crate) mod retirement;
use harw_types::{ContentDigest, DeviceId, PermissionTier};
use retirement::{OpenWork, RetirementChoices};
use serde::Serialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, active_device},
    personal_uia_provision::{INVALID_CONFIRMATION, STORAGE_ERROR, open_private},
};

/// Conversations of an instance. Those of isolated projects lie below
/// [`ISOLATED`], one directory for each part, beside the [`ROUTES`] of their
/// sessions. `harw_session_store` owns this layout.
const TRANSCRIPTS: &str = "transcripts";
const ISOLATED: &str = ".isolated";
const ROUTES: &str = "routes";
const ROUTE_SUFFIX: &str = ".route.json";
/// Memories of isolated projects, one directory for each part.
const PROJECT_PARTS: &str = "project-parts";

const RECEIVER: &str = ".personal-uia-receiver";
const RECEIVER_REQUIRED: &str =
    "Erzeuge zuerst mit harw uia lifecycle receiver --create eine lokale Zielkennung.";
const RESTORE_PENDING: &str =
    "Eine Wiederherstellung ist nicht abgeschlossen. Wiederhole restore mit derselben Bestätigung.";

#[derive(Debug, Args)]
pub struct LifecycleArgs {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Zeigt die lokale Zielkennung. --create legt bei Bedarf den privaten Hostschlüssel an.
    Receiver {
        #[arg(long)]
        create: bool,
    },
    /// Liest den gespeicherten Zustand, ohne einen laufenden Prozess zu behaupten.
    Status(Selection),
    /// Stoppt neue Nachrichten und Aufträge. Der Verlauf bleibt lesbar.
    Pause(Change),
    /// Aktiviert eine pausierte Instanz am zuständigen Host.
    Resume(Change),
    /// Nimmt keine neuen Aufträge an. Unterhaltung und laufende Arbeit bleiben unverändert.
    PauseWork(Change),
    /// Nimmt wieder neue Aufträge an.
    ResumeWork(Change),
    /// Sperrt die pausierte Instanz endgültig. Gespeicherte Daten bleiben erhalten.
    /// Die Vorschau zeigt, welche Freigaben, Termine und Arbeiten enden oder bleiben.
    Retire(RetireArgs),
    /// Übergibt einen pausierten Zustand unwiderruflich an den exakten Zielhost.
    Release {
        #[command(flatten)]
        change: Change,
        #[arg(long, value_name = "RECEIVER_ID")]
        recipient: String,
    },
    /// Übernimmt den unveränderten Datenträger nach einem Gateway-Epochenwechsel.
    /// Die Instanz bleibt bis zur ausdrücklichen Aktivierung pausiert.
    Accept(Change),
    /// Sichert den vollständigen privaten Zustand einer pausierten Instanz verschlüsselt.
    /// Freigaben, Zugangsdaten und lokale Schlüssel sind nie enthalten.
    Backup(BackupArgs),
    /// Prüft eine Sicherung und stellt sie auf Bestätigung wieder her. Die Instanz
    /// ist danach pausiert und hat keine Freigaben. Nichts wird gesendet oder wiederholt.
    Restore(RestoreArgs),
}

#[derive(Debug, Args)]
struct Selection {
    #[arg(long)]
    device: String,
    #[arg(long)]
    instance: String,
}

#[derive(Debug, Args)]
struct Change {
    #[command(flatten)]
    selection: Selection,
    /// Exakte Bestätigung der Vorschau für diesen Zustand und diese Host-Epoche.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Args)]
struct RetireArgs {
    #[command(flatten)]
    change: Change,
    /// Vorgabe für offene Arbeit ohne eigene Entscheidung. Beenden macht bereits
    /// eingetretene Wirkungen nicht rückgängig. Behalten stoppt keinen laufenden Prozess.
    #[arg(long, value_enum)]
    open_work: Option<OpenWork>,
    /// Beendet diese offene Arbeit. Mehrfach möglich.
    #[arg(long, value_name = "WORK_ID")]
    settle_work: Vec<String>,
    /// Lässt diese offene Arbeit unverändert. Mehrfach möglich.
    #[arg(long, value_name = "WORK_ID")]
    keep_work: Vec<String>,
}

#[derive(Debug, Args)]
struct BackupArgs {
    #[command(flatten)]
    change: Change,
    /// Neue Datei außerhalb des Harwness-Verzeichnisses, nicht im Ordner des Schlüssels.
    #[arg(long, value_name = "PATH")]
    file: PathBuf,
    /// Wiederherstellungsschlüssel aus harw uia memory … spaces backup create-recovery-key.
    #[arg(long, value_name = "PATH")]
    key_file: PathBuf,
}

#[derive(Debug, Args)]
struct RestoreArgs {
    #[command(flatten)]
    change: Change,
    /// Vorhandene Sicherung.
    #[arg(long, value_name = "PATH")]
    file: PathBuf,
    /// Wiederherstellungsschlüssel dieser Sicherung.
    #[arg(long, value_name = "PATH")]
    key_file: PathBuf,
    /// Bestätigt, dass kein anderes Gateway mit dieser Instanz mehr läuft oder
    /// starten kann. Erforderlich, wenn die Instanz hier fehlt.
    #[arg(long)]
    previous_coordinator_retired: bool,
}

impl RetireArgs {
    fn choices(&self) -> Result<RetirementChoices, HostError> {
        if let Some(id) = self
            .settle_work
            .iter()
            .find(|id| self.keep_work.contains(id))
        {
            return Err(HostError::Denied(format!(
                "Die Arbeit {id} kann nicht zugleich beendet und behalten werden."
            )));
        }
        let settle = self.settle_work.iter().map(|id| (id, OpenWork::Settle));
        let keep = self.keep_work.iter().map(|id| (id, OpenWork::Keep));
        Ok(RetirementChoices {
            open_work: self.open_work,
            decisions: settle
                .chain(keep)
                .map(|(id, choice)| (id.clone(), choice))
                .collect(),
        })
    }
}

impl Operation {
    fn selection(&self) -> Option<(&Selection, Option<&str>)> {
        match self {
            Self::Receiver { .. } => None,
            Self::Status(selected) => Some((selected, None)),
            Self::Pause(change)
            | Self::Resume(change)
            | Self::PauseWork(change)
            | Self::ResumeWork(change)
            | Self::Retire(RetireArgs { change, .. })
            | Self::Release { change, .. }
            | Self::Backup(BackupArgs { change, .. })
            | Self::Restore(RestoreArgs { change, .. })
            | Self::Accept(change) => Some((&change.selection, change.confirm.as_deref())),
        }
    }

    fn change(&self, target: &Target) -> Result<Option<LifecycleChange>, HostError> {
        Ok(Some(match self {
            Self::Status(_) | Self::PauseWork(_) | Self::ResumeWork(_) => return Ok(None),
            // These have their own command and are never a plain transition.
            Self::Receiver { .. } | Self::Backup(_) | Self::Restore(_) => {
                return Err(HostError::Revoked);
            }
            Self::Pause(_) => LifecycleChange::Pause,
            Self::Resume(_) => LifecycleChange::Resume,
            Self::Retire(_) => LifecycleChange::Retire,
            Self::Release { recipient, .. } => LifecycleChange::Release {
                recipient: recipient
                    .parse::<ContentDigest>()
                    .ok()
                    .filter(|id| id.to_string() == *recipient)
                    .ok_or_else(|| HostError::Denied("Ungültige Zielkennung.".into()))?,
                checkpoint: checkpoint(target)?,
            },
            Self::Accept(_) => LifecycleChange::Accept {
                checkpoint: checkpoint(target)?,
            },
        }))
    }

    /// The requested intake of new work, separate from every record change.
    fn work_paused(&self) -> Option<bool> {
        match self {
            Self::PauseWork(_) => Some(true),
            Self::ResumeWork(_) => Some(false),
            _ => None,
        }
    }
}

pub(crate) fn run(global: &GlobalArgs, args: LifecycleArgs) -> Result<(), String> {
    let value = run_json(global, args)?;
    let text = serde_json::to_string_pretty(&value).map_err(|_| STORAGE_ERROR)?;
    Printer::new(global.output()).value(&text, value)
}

pub(crate) fn run_json(global: &GlobalArgs, args: LifecycleArgs) -> Result<Value, String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    Ok(match args.operation {
        Operation::Receiver { create } => {
            let id = receiver(&home, create)
                .map_err(|_| STORAGE_ERROR)?
                .ok_or(RECEIVER_REQUIRED)?;
            json!({"version": 1, "receiver_id": id})
        }
        // The instance can be missing here, so it is not opened first.
        Operation::Restore(args) => restore::run(&home, &args)?,
        operation => {
            let (selected, confirm) = operation.selection().ok_or(INVALID_CONFIRMATION)?;
            let device =
                DeviceId::try_from_str(&selected.device).map_err(|_| "Ungültige Geräte-ID.")?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            let target = runtime.block_on(Target::open_for_lifecycle(
                &home,
                &device,
                Some(&selected.instance),
            ))?;
            inspect_or_apply(&home, &target, &operation, confirm)
                .map_err(|error| error.to_string())?
        }
    })
}

fn inspect_or_apply(
    home: &Path,
    target: &Target,
    operation: &Operation,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    let transfer = matches!(operation, Operation::Release { .. } | Operation::Accept(_));
    let needs_pin = !matches!(operation, Operation::Status(_))
        && (transfer || target.record().lifecycle.host.is_some());
    let local_pin = || -> Result<Option<ContentDigest>, HostError> {
        if !needs_pin {
            return Ok(None);
        }
        let id =
            receiver(home, false)?.ok_or_else(|| HostError::Denied(RECEIVER_REQUIRED.into()))?;
        Ok(Some(id))
    };
    let identity = local_pin()?;
    let records = RecordStore::new(&target.remote_dir().join("host"));
    let epoch = records.durable_epoch()?;
    let require_owner = || -> Result<(), HostError> {
        if active_device(target.remote_dir(), target.member())?.tier != PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        Ok(())
    };
    if !matches!(operation, Operation::Status(_)) {
        target.with_current_catalog(|catalog, record| {
            if catalog.restore_pending(&record.instance)? {
                return Err(HostError::Busy(RESTORE_PENDING.into()));
            }
            Ok(())
        })?;
    }
    if let Operation::Backup(args) = operation {
        return backup::run(target, args, confirm, epoch, identity);
    }
    if let Operation::Retire(args) = operation {
        return retirement::run(target, &args.choices()?, confirm, epoch, identity);
    }
    if transfer {
        target.with_current_catalog(|_, _| require_owner())?;
    }
    // Pausing has already fenced canonical writes. Hashing the retained
    // transcript must not block enrollment or another instance's writer.
    let change = operation.change(target)?;
    // A transfer can create the lock file. Acquire it only after an exact
    // confirmation, and never while holding policy or epoch locks.
    let lease = if transfer && let (Some(token), Some(change)) = (confirm, change) {
        let exact = confirmation(target, target.record(), change, epoch, identity)?;
        if token != exact.to_string() {
            return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
        }
        let lease = TransferLease::acquire_all(&target.instance_dir(), target.record())?;
        let retained = match change {
            LifecycleChange::Release { checkpoint, .. }
            | LifecycleChange::Accept { checkpoint } => checkpoint,
            _ => return Err(HostError::Revoked),
        };
        if checkpoint(target)? != retained {
            return Err(HostError::Revoked);
        }
        Some(lease)
    } else {
        None
    };
    target.with_current_catalog(|catalog, record| {
        require_owner()?;
        if local_pin()? != identity {
            return Err(HostError::Revoked);
        }
        records
            .with_stable_epoch(epoch.get(), || {
                let intake = catalog.work_intake(record);
                let mut value = stored(record, epoch, &intake);
                if let Some(paused) = operation.work_paused() {
                    require_local_writer(target)?;
                    let intake = intake?;
                    let next = intake.successor(paused)?;
                    let review = ("work_intake", intake, paused);
                    let exact = confirmation(target, record, review, epoch, identity)?;
                    let action = if paused { "pause_work" } else { "resume_work" };
                    value["change"] = json!({"action": action});
                    value["next_work_paused"] = json!(next.paused);
                    value["next_work_revision"] = json!(next.revision);
                    match confirm {
                        None => {
                            value["state"] = json!("preview");
                            value["confirmation"] = json!(exact);
                        }
                        Some(token) if token == exact.to_string() => {
                            let stored = catalog
                                .change_work_intake(record, intake, paused, epoch, identity)?;
                            value["state"] = json!("applied");
                            value["work_paused"] = json!(stored.paused);
                            value["work_revision"] = json!(stored.revision);
                        }
                        Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
                    }
                    return Ok(value);
                }
                let Some(change) = change else {
                    // Unreadable stays null, which is not the same as false.
                    value["restore_pending"] =
                        json!(catalog.restore_pending(&record.instance).ok());
                    value["measurements"] = crate::personal_uia_metrics::report(target);
                    return Ok(value);
                };
                require_local_writer(target)?;
                let next = record.lifecycle_successor(change, epoch, identity)?;
                let exact = confirmation(target, record, change, epoch, identity)?;
                value["change"] = json!(change);
                value["next_revision"] = json!(next.config_revision);
                value["next_lifecycle"] = json!(next.lifecycle.state);
                match confirm {
                    None => {
                        value["state"] = json!("preview");
                        value["confirmation"] = json!(exact);
                    }
                    Some(token) if token == exact.to_string() => {
                        for lease in lease.iter().flatten() {
                            lease.validate()?;
                        }
                        catalog.change_lifecycle(record, change, epoch, identity)?;
                        value["state"] = json!("applied");
                        value["revision"] = json!(next.config_revision);
                        value["lifecycle"] = json!(next.lifecycle.state);
                        value["host"] = json!(next.lifecycle.host);
                        value["minimum_epoch"] = json!(next.lifecycle.minimum_epoch);
                    }
                    Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
                }
                Ok(value)
            })
            .ok_or(HostError::Revoked)?
    })
}

/// The fields every answer about one instance has.
fn stored(
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    intake: &Result<PersonalUiaWorkIntake, HostError>,
) -> Value {
    // An unknown intake stays null and never blocks the whole-instance switch.
    let intake = intake.as_ref().ok();
    json!({
        "version": 1,
        "state": "stored",
        "instance_id": record.instance.instance_id,
        "coordinator": record.coordinator_node,
        "epoch": epoch,
        "revision": record.config_revision,
        "lifecycle": record.lifecycle.state,
        "host": record.lifecycle.host,
        "minimum_epoch": record.lifecycle.minimum_epoch,
        "runtime_verified": false,
        "work_paused": intake.map(|state| state.paused),
        "work_revision": intake.map(|state| state.revision),
    })
}

fn confirmation(
    target: &Target,
    record: &PersonalUiaRecord,
    change: impl Serialize,
    epoch: NonZeroU64,
    identity: Option<ContentDigest>,
) -> Result<ContentDigest, HostError> {
    let member = target.member();
    let review = serde_json::to_vec(&(
        "harw.personal-uia.lifecycle/v1",
        target.profile_name(),
        target.directory_identity()?,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        record,
        epoch,
        identity,
        change,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&review))
}

pub(crate) fn hosted_here(home: &Path, record: &PersonalUiaRecord) -> bool {
    matches!(
        record.lifecycle.state,
        PersonalUiaState::Active | PersonalUiaState::Paused
    ) && record
        .lifecycle
        .host
        .is_none_or(|pin| receiver(home, false).is_ok_and(|id| id == Some(pin)))
}

// The receiver secret stays outside profiles/. Never serialize it, accept it
// as an argument, or create a missing key as part of a status, mount or claim.
fn receiver(home: &Path, create: bool) -> io::Result<Option<ContentDigest>> {
    let root = match open_private(home) {
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            let parent = home
                .parent()
                .ok_or_else(|| io::Error::other(STORAGE_ERROR))?;
            let name = home
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other(STORAGE_ERROR))?;
            let parent = File::from(harw_fsutil::open_dir_nofollow(parent)?);
            crate::personal_uia_provision::private_child(&parent, name)?
        }
        other => other?,
    };
    let name = Path::new(RECEIVER);
    let read = || open_beneath(root.as_fd(), name, OpenMode::read_only());
    let mut file = match read() {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
            let mut nonce = Zeroizing::new([0u8; 32]);
            getrandom::fill(nonce.as_mut()).map_err(|_| io::Error::other(STORAGE_ERROR))?;
            let mut output = open_beneath(root.as_fd(), name, OpenMode::write_create_new(0o600))?;
            output.write_all(&nonce[..])?;
            output.sync_all()?;
            root.sync_all()?;
            read()?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() != 32 || !same_file_at(root.as_fd(), name, &file)? {
        return Err(io::Error::other(STORAGE_ERROR));
    }
    let mut nonce = Zeroizing::new([0u8; 32]);
    file.read_exact(nonce.as_mut())?;
    let after = file.metadata()?;
    if (meta.ctime(), meta.ctime_nsec(), meta.len(), meta.nlink())
        != (
            after.ctime(),
            after.ctime_nsec(),
            after.len(),
            after.nlink(),
        )
        || !same_file_at(root.as_fd(), name, &file)?
    {
        return Err(io::Error::other(STORAGE_ERROR));
    }
    let mut machine = String::new();
    let local = open_nofollow(Path::new("/etc/machine-id"), OpenMode::read_only())?;
    let meta = local.metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(STORAGE_ERROR));
    }
    local.take(34).read_to_string(&mut machine)?;
    let machine = machine.strip_suffix('\n').unwrap_or(&machine);
    if machine.len() != 32
        || !machine.bytes().all(|ch| ch.is_ascii_hexdigit())
        || machine.bytes().all(|ch| ch == b'0')
    {
        return Err(io::Error::other(STORAGE_ERROR));
    }
    let mut input = Zeroizing::new(b"harw.personal-uia.host/v1\0".to_vec());
    input.extend_from_slice(machine.as_bytes());
    input.extend_from_slice(&nonce[..]);
    Ok(Some(ContentDigest::of(&input)))
}

/// A directory below an open one, None only for a missing one. A link or
/// another entry of that name is an error.
fn real_directory(parent: &File, name: &str) -> Result<Option<File>, HostError> {
    let name = Path::new(name);
    match entry_type_at(parent.as_fd(), name)? {
        None => Ok(None),
        Some(EntryType::Dir) => Ok(Some(open_dir_at(parent.as_fd(), name)?)),
        Some(_) => Err(HostError::Revoked),
    }
}

/// The isolated parts in the directory `name`, sorted. Anything that is no
/// part, except the routes beside the conversations, is an error.
fn parts_below(parent: &File, name: &str) -> Result<BTreeSet<PartId>, HostError> {
    let mut parts = BTreeSet::new();
    let Some(directory) = real_directory(parent, name)? else {
        return Ok(parts);
    };
    for entry in read_dir_names(directory.as_fd())? {
        let entry = entry.to_str().ok_or(HostError::Revoked)?;
        real_directory(&directory, entry)?.ok_or(HostError::Revoked)?;
        if name == ISOLATED && entry == ROUTES {
            continue;
        }
        parts.insert(PartId::parse(entry).map_err(|_| HostError::Revoked)?);
    }
    Ok(parts)
}

/// How many isolated projects have a memory or conversations in this instance.
/// A deleted memory whose conversations are kept counts as well.
fn project_memories(instance: &File) -> Result<usize, HostError> {
    let mut parts = parts_below(instance, PROJECT_PARTS)?;
    if let Some(transcripts) = real_directory(instance, TRANSCRIPTS)? {
        parts.extend(parts_below(&transcripts, ISOLATED)?);
    }
    Ok(parts.len())
}

fn checkpoint(target: &Target) -> Result<ContentDigest, HostError> {
    let record = target.record();
    if !matches!(
        record.lifecycle.state,
        PersonalUiaState::Paused | PersonalUiaState::Released { .. }
    ) {
        return Err(HostError::Revoked);
    }
    let dir = target.instance_dir().join(TRANSCRIPTS);
    let store = TranscriptStore::new(&dir);
    let root = open_private(&dir)?;
    let path = store.transcript_path(&record.canonical_session)?;
    let name = Path::new(path.file_name().ok_or(HostError::Revoked)?);
    let contents = match open_beneath(root.as_fd(), name, OpenMode::read_only()) {
        Ok(file) => Some(transcript_digest(&root, name, file)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let commitment = serde_json::to_vec(&(
        "harw.personal-uia.retained-transcript/v1",
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.canonical_session,
        &record.definition,
        record.created_at,
        &record.model_route,
        &record.profile_policy,
        contents,
    ))
    .map_err(|_| HostError::Revoked)?;
    with_project_transcripts(&dir, ContentDigest::of(&commitment))
}

/// Extend a checkpoint by the conversations of all isolated projects. Without
/// one it stays exactly `first`. An unverifiable route is an error.
fn with_project_transcripts(dir: &Path, first: ContentDigest) -> Result<ContentDigest, HostError> {
    let store = TranscriptStore::new(dir);
    let mut rows = Vec::new();
    for part in parts_below(&open_private(dir)?, ISOLATED)? {
        let folder = part_sessions_root(dir, &part)
            .ok()
            .flatten()
            .ok_or(HostError::Revoked)?;
        let directory = open_private(&folder)?;
        for session in list_sessions(dir, Some(&part)).map_err(|_| HostError::Revoked)? {
            let path = store
                .transcript_path(&session)
                .map_err(|_| HostError::Revoked)?;
            let name = Path::new(path.file_name().ok_or(HostError::Revoked)?);
            let file = open_beneath(directory.as_fd(), name, OpenMode::read_only())?;
            rows.push((
                part.clone(),
                session,
                transcript_digest(&directory, name, file)?,
            ));
        }
    }
    if rows.is_empty() {
        return Ok(first);
    }
    let commitment = serde_json::to_vec(&(
        "harw.personal-uia.retained-project-transcripts/v1",
        first,
        rows,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&commitment))
}

fn transcript_digest(root: &File, name: &Path, file: File) -> Result<ContentDigest, HostError> {
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 {
        return Err(HostError::Revoked);
    }
    // Bound the read to the original length even if another local writer
    // grows the file. Large histories use constant memory.
    let mut digest = blake3::Hasher::new();
    let read = io::copy(&mut (&file).take(meta.len()), &mut digest)?;
    let now = file.metadata()?;
    if read != meta.len()
        || now.len() != meta.len()
        || now.nlink() != 1
        || now.ctime() != meta.ctime()
        || now.ctime_nsec() != meta.ctime_nsec()
        || !same_file_at(root.as_fd(), name, &file)?
    {
        return Err(HostError::Revoked);
    }
    Ok(ContentDigest::of(digest.finalize().as_bytes()))
}

#[cfg(test)]
mod tests;
