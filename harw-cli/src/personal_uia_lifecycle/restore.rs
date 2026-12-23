//! Restore of one assistant from its encrypted backup. The whole file is
//! checked first and staged beside the live state. A journal names every move
//! before it happens, so an interrupted run either returns the old state or,
//! where nothing existed before, goes on to the paused new one.
//!
//! The restored assistant is always paused under a higher revision and needs
//! a later gateway start. No right comes back and nothing is sent or run
//! again. Work that had started before the backup stays of unknown outcome.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File,
    io::{self, BufReader, Read as _, Seek as _, SeekFrom, Write as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, entry_type_at,
    open_beneath, open_dir_at, read_dir_names, rename_noreplace_at, write_atomic_at_with_outcome,
};
use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey, AssistantScope};
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{
        PersonalUiaCatalog, PersonalUiaFloor, PersonalUiaLifecycle, PersonalUiaRecord,
        PersonalUiaState,
    },
    uia_grants::AssistantMembershipGate as _,
};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ISOLATED, PROJECT_PARTS, RECEIVER_REQUIRED, RESTORE_PENDING, RestoreArgs, Selection,
    TRANSCRIPTS, TransferLease, backup,
    bundle::{
        self, EntryKind, Manifest, Piece, Place, REPLACED, STAGING, Verified, WorkRow, denied,
        shared_name,
    },
    checkpoint, real_directory, receiver,
    retirement::{self, guarded, pin},
};
use crate::{
    admin::membership::Registry,
    personal_uia_grant::{Target, active_device},
    personal_uia_memory::{
        self,
        custody::{self, RecoveryKey},
    },
    personal_uia_provision::{
        INVALID_CONFIRMATION, STORAGE_ERROR, STORE, installed_for_setup, local_coordinator,
        lock_current_remote, open_private, private_child,
    },
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::{
        CONFIG_FILE, Config, FLEET_FILE, StoreSlot, load_profile,
    },
};

const JOURNAL: &str = "journal.json";
const MAX_JOURNAL: u64 = 8 * 1024 * 1024;
const NEW: &str = "new";
const OLD: &str = "old";
const ASIDE: &str = "aside";
const SIDE: &str = "sidecars";
/// The lock of `personal_uia_provision`, which is private there. Both create
/// instance directories and extend the profile index.
const PROVISION_LOCK: &str = ".personal-uia-provision.lock";

const FOREIGN: &str =
    "Diese Sicherung gehört zu einer anderen Instanz, einem anderen Eigentümer oder Coordinator.";
const NEWER: &str = "Hier ist ein neuerer Stand der Instanz bekannt. Eine ältere Sicherung wird nicht darüber wiederhergestellt.";
const ENDED: &str = "Die Instanz wurde hier stillgelegt oder übergeben. Das ist endgültig.";
const PREVIOUS: &str = "Die Instanz fehlt hier. Stelle sicher, dass kein anderes Gateway sie noch ausführt, und wiederhole den Befehl mit --previous-coordinator-retired.";
const OCCUPIED: &str = "Der Platz oder die Gesprächs-ID der Instanz ist hier bereits belegt.";
const ROLLED_BACK: &str = "Die unterbrochene Wiederherstellung wurde zurückgenommen. Der vorherige Stand gilt wieder, bereits entzogene Rechte bleiben entzogen. Erstelle für einen neuen Versuch eine neue Vorschau.";
const SHARED_WRITER: &str = "Eine Wiederherstellung benötigt ein eindeutig freigegebenes lokales Gateway-Zustandsverzeichnis.";
const CHANGED: &str =
    "Der Zustand hat sich während der Wiederherstellung geändert. Erstelle eine neue Vorschau.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// The instance exists here and its data is exchanged.
    Replace,
    /// The instance is missing here.
    Import,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Only the staging directory was written. It can be thrown away.
    Staged,
    /// Live names may have moved. Goes back until the new record is published.
    Swapping,
    /// Nothing existed before. Goes forward only.
    Importing,
    /// The new record is live and may already have changed. Only cleanup is
    /// left.
    Published,
}

/// The durable intent of one confirmed restore, without contents.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u8,
    /// The exact confirmation.
    id: ContentDigest,
    phase: Phase,
    mode: Mode,
    legacy: bool,
    current: Option<PersonalUiaRecord>,
    next: PersonalUiaRecord,
    bundle: ContentDigest,
    /// Live names that move into the staging directory.
    old: Vec<String>,
    /// Staged names that become live.
    new: Vec<String>,
    grant_revision: Option<NonZeroU64>,
    forgotten: BTreeMap<ContentDigest, NonZeroU64>,
    /// Open work of the backup. None = it was not readable then.
    open_work: Option<Vec<WorkRow>>,
    /// What ended after the exchange.
    ended: Vec<Value>,
    sidecars_kept: Vec<String>,
}

fn changed() -> HostError {
    HostError::Busy(CHANGED.into())
}

fn storage() -> HostError {
    HostError::Storage(STORAGE_ERROR.into())
}

fn unfinished(id: ContentDigest) -> HostError {
    HostError::Busy(format!("{RESTORE_PENDING} Bestätigung: {id}"))
}

fn pending(cause: &HostError) -> HostError {
    HostError::Storage(format!("{RESTORE_PENDING} Ursache: {cause}"))
}

/// A private directory, None only for a missing one.
fn existing(path: &Path) -> Result<Option<File>, HostError> {
    match open_private(path) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn names(directory: &File) -> Result<Vec<String>, HostError> {
    read_dir_names(directory.as_fd())?
        .into_iter()
        .map(|name| name.into_string().map_err(|_| storage()))
        .collect()
}

fn has(directory: &File, name: &str) -> Result<bool, HostError> {
    Ok(entry_type_at(directory.as_fd(), Path::new(name))?.is_some())
}

fn shift(from: &File, name: &str, to: &File, target: &str) -> Result<(), HostError> {
    rename_noreplace_at(from.as_fd(), Path::new(name), to.as_fd(), Path::new(target))?;
    Ok(())
}

/// Live names that a restore exchanges. The grants stay, because their rows
/// are revoked in place, and locks stay for their current holders. Memories of
/// isolated projects are in no backup and never move.
fn movable(root: &File, legacy: bool) -> Result<Vec<String>, HostError> {
    Ok(names(root)?
        .into_iter()
        .filter(|name| {
            name != "grants"
                && name != PROJECT_PARTS
                && name != STAGING
                && !name.starts_with(REPLACED)
                && !name.ends_with(".lock")
                && !shared_name(name, legacy)
        })
        .collect())
}

impl Journal {
    fn load(instance: &Path) -> Result<Option<Self>, HostError> {
        let Some(work) = existing(&instance.join(STAGING))? else {
            return Ok(None);
        };
        let file = match open_beneath(work.as_fd(), Path::new(JOURNAL), OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file).take(MAX_JOURNAL + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_JOURNAL || file.metadata()?.nlink() != 1 {
            return Err(storage());
        }
        let journal: Self = serde_json::from_slice(&bytes).map_err(|_| storage())?;
        let plain = |name: &String| {
            !name.is_empty() && !name.contains(['/', '\0']) && name != "." && name != ".."
        };
        if journal.version != 1 || !journal.old.iter().chain(&journal.new).all(plain) {
            return Err(storage());
        }
        Ok(Some(journal))
    }

    fn save(&self, work: &File) -> Result<(), HostError> {
        let bytes = serde_json::to_vec(self).map_err(|_| storage())?;
        if bytes.len() as u64 > MAX_JOURNAL {
            return Err(storage());
        }
        match write_atomic_at_with_outcome(
            work.as_fd(),
            OsStr::new(JOURNAL),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(storage()),
        }
    }

    /// Name of the directory that keeps the replaced data.
    fn previous(&self) -> String {
        let id = self.id.to_string();
        format!("{REPLACED}{}", id.get(..16).unwrap_or(&id))
    }

    fn report(&self, cleanup_pending: bool) -> Value {
        let mut unknown: Vec<&str> = Vec::new();
        let mut seen = BTreeSet::new();
        for row in &self.ended {
            let Some(work) = row["work"].as_str() else {
                continue;
            };
            seen.insert(work);
            if row["outcome"] == "outcome_unknown" {
                unknown.push(work);
            }
        }
        // Work of the backup that this host does not know can have ended
        // anywhere.
        let elsewhere = self.open_work.iter().flatten();
        unknown.extend(
            elsewhere
                .map(|row| row.work.as_str())
                .filter(|work| !seen.contains(work)),
        );
        json!({
            "version": 1,
            "state": "applied",
            "change": {"action": "restore"},
            "mode": self.mode,
            "instance_id": self.next.instance.instance_id,
            "revision": self.next.config_revision,
            "lifecycle": self.next.lifecycle.state,
            "minimum_epoch": self.next.lifecycle.minimum_epoch,
            "bundle_digest": self.bundle,
            "work": self.ended,
            "outcome_unknown": unknown,
            "open_work_known": self.open_work.is_some(),
            "sidecars_kept": self.sidecars_kept,
            "previous_data": (self.mode == Mode::Replace).then(|| self.previous()),
            "cleanup_pending": cleanup_pending,
            "new_device_grants_required": true,
            "gateway_restart_required": true,
        })
    }
}

/// Remove the staging directory. It never contains the only copy of live data
/// at this point, and a remaining one refuses the removal.
fn discard(instance: &Path) -> Result<(), HostError> {
    let path = instance.join(STAGING);
    if existing(&path)?.is_none() {
        return Ok(());
    }
    if let Some(old) = existing(&path.join(OLD))?
        && !names(&old)?.is_empty()
    {
        return Err(storage());
    }
    std::fs::remove_dir_all(&path)?;
    open_private(instance)?.sync_all()?;
    Ok(())
}

/// Exchange the live names. Every one of them is already in the journal. The
/// conversations of isolated projects are in no backup, so the last step
/// carries them with their routes into the restored transcripts.
fn swap(root: &File, work: &File, journal: &Journal) -> Result<(), HostError> {
    let new = open_dir_at(work.as_fd(), Path::new(NEW))?;
    if let Some(staged) = real_directory(&new, TRANSCRIPTS)?
        && has(&staged, ISOLATED)?
    {
        return Err(storage());
    }
    let old = private_child(work, OLD)?;
    for name in &journal.old {
        shift(root, name, &old, name)?;
    }
    for name in &journal.new {
        shift(&new, name, root, name)?;
    }
    if let Some(replaced) = real_directory(&old, TRANSCRIPTS)?
        && has(&replaced, ISOLATED)?
    {
        let live = real_directory(root, TRANSCRIPTS)?.ok_or_else(storage)?;
        shift(&replaced, ISOLATED, &live, ISOLATED)?;
        live.sync_all()?;
        replaced.sync_all()?;
    }
    for directory in [&old, &new, root, work] {
        directory.sync_all()?;
    }
    Ok(())
}

/// Take back the last step of [`swap`]. It comes before every other move,
/// because the staged transcripts are thrown away once they are staged again.
fn uncarry(root: &File, old: &File, new: &File) -> Result<(), HostError> {
    // The live transcripts are then still or again the original ones.
    if has(new, TRANSCRIPTS)? {
        return Ok(());
    }
    let (Some(replaced), Some(live)) = (
        real_directory(old, TRANSCRIPTS)?,
        real_directory(root, TRANSCRIPTS)?,
    ) else {
        return Ok(());
    };
    if !has(&live, ISOLATED)? {
        return Ok(());
    }
    if has(&replaced, ISOLATED)? {
        return Err(storage());
    }
    shift(&live, ISOLATED, &replaced, ISOLATED)?;
    replaced.sync_all()?;
    live.sync_all()?;
    Ok(())
}

/// Return every live name after an interruption at any point of [`swap`] or
/// after it. Repeating this is allowed until the staging directory is gone.
fn unswap(root: &File, work: &File, journal: &Journal) -> Result<(), HostError> {
    let old = private_child(work, OLD)?;
    let new = private_child(work, NEW)?;
    let aside = private_child(work, ASIDE)?;
    let away = |name: &str| -> Result<(), HostError> {
        let mut target = name.to_owned();
        let mut index = 0_u32;
        while has(&aside, &target)? {
            index = index.checked_add(1).ok_or_else(storage)?;
            target = format!("{name}.{index}");
        }
        shift(root, name, &aside, &target)
    };
    uncarry(root, &old, &new)?;
    for name in &journal.new {
        // A staged name that is still staged never became live. The live one
        // of the same name is then the original.
        if !has(&new, name)? && has(root, name)? {
            shift(root, name, &new, name)?;
        }
    }
    for name in movable(root, journal.legacy)? {
        if !journal.old.contains(&name) {
            away(&name)?;
        }
    }
    for name in &journal.old {
        if has(&old, name)? {
            if has(root, name)? {
                away(name)?;
            }
            shift(&old, name, root, name)?;
        }
        if !has(root, name)? {
            return Err(storage());
        }
    }
    for directory in [root, &old, &new, &aside, work] {
        directory.sync_all()?;
    }
    Ok(())
}

/// Move the staged names of an import. A repeated run skips what is there.
fn place_new(root: &File, work: &File, journal: &Journal) -> Result<(), HostError> {
    let new = open_dir_at(work.as_fd(), Path::new(NEW))?;
    for name in &journal.new {
        match (has(&new, name)?, has(root, name)?) {
            (true, false) => shift(&new, name, root, name)?,
            (false, true) => {}
            _ => return Err(storage()),
        }
    }
    for directory in [&new, root, work] {
        directory.sync_all()?;
    }
    Ok(())
}

/// Whether live data was moved away and has not come back.
fn exchanged(root: &File, work: &File, journal: &Journal) -> Result<bool, HostError> {
    if has(root, &journal.previous())? {
        return Ok(true);
    }
    Ok(has(work, OLD)? && !names(&open_dir_at(work.as_fd(), Path::new(OLD))?)?.is_empty())
}

/// Decide an interrupted exchange: finish it if the new record is written,
/// otherwise return the old state. The caller holds the guards. False means
/// that nothing of the staging directory is live any more.
fn settle(
    catalog: &PersonalUiaCatalog,
    root: &File,
    work: &File,
    journal: &Journal,
) -> Result<bool, HostError> {
    if journal.phase == Phase::Published {
        return Ok(true);
    }
    let next = &journal.next;
    let current = journal.current.as_ref().ok_or_else(storage)?;
    let record = catalog.read(&next.instance)?.ok_or(HostError::Revoked)?;
    if catalog.restore_pending(&next.instance)? {
        if record == *next {
            catalog.complete_restore(next, journal.id)?;
            return Ok(true);
        }
        if record != *current {
            return Err(HostError::Revoked);
        }
        unswap(root, work, journal)?;
        catalog.abandon_restore(current, journal.id)?;
    } else if exchanged(root, work, journal)? {
        // The fence is lifted only after a publication or a rollback, and a
        // rollback has returned everything. Since then the owner can have
        // changed the restored assistant like any other.
        return (record.config_revision >= next.config_revision)
            .then_some(true)
            .ok_or(HostError::Revoked);
    }
    // Without a fence and without an exchange the live names are untouched
    // and may already have been in use again.
    Journal {
        phase: Phase::Staged,
        ..journal.clone()
    }
    .save(work)?;
    Ok(false)
}

/// Whether an import is complete. The fence stands from before the first
/// record until then, and afterwards the owner can change the assistant.
fn imported(catalog: &PersonalUiaCatalog, journal: &Journal) -> Result<bool, HostError> {
    let next = &journal.next;
    Ok(journal.phase == Phase::Published
        || (!catalog.restore_pending(&next.instance)?
            && catalog
                .read(&next.instance)?
                .is_some_and(|record| record.config_revision >= next.config_revision)))
}

/// The new record is published. What remains cannot fail the restore, and
/// repeating it never moves live data.
fn finish_replace(directory: &Path, mut journal: Journal) -> Value {
    let cleaned = (|| {
        let root = open_private(directory)?;
        let work = open_private(&directory.join(STAGING))?;
        journal.phase = Phase::Published;
        journal.save(&work)?;
        if has(&work, OLD)? {
            shift(&work, OLD, &root, &journal.previous())?;
            root.sync_all()?;
            work.sync_all()?;
        }
        discard(directory)
    })();
    journal.report(cleaned.is_err())
}

/// Writes the entries of a checked backup into the staging directory.
struct Stage<'a> {
    root: &'a File,
    key: &'a RecoveryKey,
    open: Option<File>,
    directories: BTreeSet<String>,
}

impl Stage<'_> {
    /// Every name on the way was checked by the table of the bundle.
    fn directory(&mut self, parent: &str) -> Result<File, HostError> {
        let mut directory = self.root.try_clone()?;
        for part in parent.split('/').filter(|part| !part.is_empty()) {
            directory = private_child(&directory, part)?;
        }
        self.directories.insert(parent.to_owned());
        Ok(directory)
    }

    fn take(&mut self, piece: &Piece<'_>) -> Result<(), HostError> {
        if piece.first {
            let (parent, name) = piece.path.rsplit_once('/').unwrap_or(("", piece.path));
            let directory = self.directory(parent)?;
            self.open = Some(open_beneath(
                directory.as_fd(),
                Path::new(name),
                OpenMode::write_create_new(0o600),
            )?);
        }
        let file = self.open.as_mut().ok_or_else(storage)?;
        if piece.kind == EntryKind::Plain {
            file.write_all(piece.bytes)?;
        } else {
            let (root, key) = (self.root, self.key);
            let bytes = bundle::reseal(
                piece.kind,
                piece.path,
                piece.bytes,
                &mut |purpose, value| custody::import(root, purpose, value, key),
            )?;
            file.write_all(&bytes)?;
        }
        if piece.last {
            file.sync_all()?;
            self.open = None;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), HostError> {
        for parent in std::mem::take(&mut self.directories) {
            self.directory(&parent)?.sync_all()?;
        }
        self.root.sync_all()?;
        Ok(())
    }
}

/// Zero for a record without a required epoch.
fn minimum_epoch(record: &PersonalUiaRecord) -> u64 {
    record.lifecycle.minimum_epoch.map_or(0, NonZeroU64::get)
}

/// Refuse everything that would bring back a past state. An assistant that
/// was resumed or changed after the backup is newer, whatever it contains.
fn acceptable(
    manifest: &Manifest,
    current: Option<&PersonalUiaRecord>,
    floor: Option<PersonalUiaFloor>,
) -> Result<(), HostError> {
    if floor.is_some_and(|floor| floor.restoring) {
        return Err(HostError::Busy(RESTORE_PENDING.into()));
    }
    let ended = current.is_some_and(|record| {
        matches!(
            record.lifecycle.state,
            PersonalUiaState::Retired | PersonalUiaState::Released { .. }
        )
    });
    if ended || floor.is_some_and(|floor| floor.retired) {
        return Err(denied(ENDED));
    }
    let revision = manifest.record.config_revision;
    // A restored record requires an epoch that only the next gateway start
    // reaches. A backup from before that start knows it through its record.
    let epoch = manifest.epoch.get().max(minimum_epoch(&manifest.record));
    // A gateway restart alone does not raise the epoch of the floor.
    let newer = floor.is_some_and(|floor| {
        floor.config_revision > revision.get() || floor.coordinator_epoch > epoch
    }) || current.is_some_and(|record| {
        record.config_revision > revision
            || (record.config_revision == revision && *record != manifest.record)
    });
    if newer {
        return Err(denied(NEWER));
    }
    Ok(())
}

/// The only record that a restore publishes. The model route and the profile
/// policy stay, because leaving them out would allow more than before.
fn successor(
    manifest: &Manifest,
    current: Option<&PersonalUiaRecord>,
    floor: Option<PersonalUiaFloor>,
    durable: NonZeroU64,
    host: ContentDigest,
) -> Result<PersonalUiaRecord, HostError> {
    let above = |values: [u64; 5]| {
        values
            .into_iter()
            .max()
            .and_then(|highest| highest.checked_add(1))
            .and_then(NonZeroU64::new)
            .ok_or(HostError::Revoked)
    };
    Ok(PersonalUiaRecord {
        config_revision: above([
            manifest.record.config_revision.get(),
            floor.map_or(0, |floor| floor.config_revision),
            current.map_or(0, |record| record.config_revision.get()),
            0,
            0,
        ])?,
        lifecycle: PersonalUiaLifecycle {
            state: PersonalUiaState::Paused,
            host: Some(host),
            minimum_epoch: Some(above([
                manifest.epoch.get(),
                durable.get(),
                floor.map_or(0, |floor| floor.coordinator_epoch),
                current.map_or(0, minimum_epoch),
                minimum_epoch(&manifest.record),
            ])?),
        },
        ..manifest.record.clone()
    })
}

/// The admitted owner and the local installation that receives the backup.
struct Site {
    home: PathBuf,
    profile_name: String,
    remote_dir: PathBuf,
    remote: File,
    profile_sessions: PathBuf,
    config: harw_config::ResolvedConfig,
    registry: Registry,
    device: DeviceId,
    member: VerifiedUserMembership,
    node: NodeId,
    fingerprint: [u8; 32],
    key: AssistantInstanceKey,
    receiver: ContentDigest,
    runtime: tokio::runtime::Runtime,
}

/// The opened backup and its key.
struct Source {
    file: File,
    key: RecoveryKey,
    verified: Verified,
}

struct Plan {
    mode: Mode,
    slot: StoreSlot,
    current: Option<PersonalUiaRecord>,
    next: PersonalUiaRecord,
    minimum: NonZeroU64,
    epoch: NonZeroU64,
    token: ContentDigest,
}

/// Preview a restore, apply exactly the confirmed one, or continue it.
pub(super) fn run(home: &Path, args: &RestoreArgs) -> Result<Value, String> {
    let site = Site::open(home, &args.change.selection)?;
    site.run(args).map_err(|error| error.to_string())
}

impl Site {
    fn open(home: &Path, selection: &Selection) -> Result<Self, String> {
        let device =
            DeviceId::try_from_str(&selection.device).map_err(|_| "Ungültige Geräte-ID.")?;
        let instance_id = AssistantInstanceId::parse(&selection.instance)
            .map_err(|_| "Ungültige Personal-UIA-Instanz-ID.")?;
        let profile_name = harw_home::active_profile_name(home);
        let profile = harw_home::profile_dir(home, &profile_name)
            .map_err(|_| "Aktives Profil nicht verfügbar.")?;
        let remote_dir = profile.join(STATE_DIR_NAME).join("remote");
        let remote = open_private(&remote_dir).map_err(|_| STORAGE_ERROR)?;
        let registry = Registry::open(remote_dir.clone())?;
        let member = registry.owner_provisioning_membership(&device)?;
        let config = harw_config::discover_config(&[home.to_path_buf(), profile.clone()])
            .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let (node, fingerprint) = runtime.block_on(local_coordinator(&config))?;
        let store_dir = config.harness.session.store_dir.trim();
        let profile_sessions = if store_dir.is_empty() {
            profile.join("sessions")
        } else {
            profile.join(store_dir)
        };
        let scope = AssistantScope {
            issuer: node.clone(),
            issuer_key_fingerprint: fingerprint,
            tenant: member.tenant.clone(),
            user_id: member.user_id.clone(),
        };
        scope
            .validate()
            .map_err(|_| "Mitgliedschaft passt nicht zur lokalen Personal-UIA-Autorität.")?;
        let receiver = receiver(home, false)
            .map_err(|_| STORAGE_ERROR)?
            .ok_or(RECEIVER_REQUIRED)?;
        Ok(Self {
            home: home.to_path_buf(),
            profile_name,
            remote_dir,
            remote,
            profile_sessions,
            config,
            registry,
            device,
            member,
            node,
            fingerprint,
            key: AssistantInstanceKey { scope, instance_id },
            receiver,
            runtime,
        })
    }

    /// The guards of a restore while the instance itself may be missing: the
    /// device policy, the exact Owner membership, this host and its profile.
    fn with_owner<T>(
        &self,
        operation: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let _policy =
            lock_current_remote(&self.remote_dir, &self.remote).map_err(HostError::Storage)?;
        let mut operation = Some(operation);
        let mut result = None;
        self.registry.with_current_member(&self.member, &mut || {
            if active_device(&self.remote_dir, &self.member)?.tier != PermissionTier::Owner
                || harw_home::active_profile_name(&self.home) != self.profile_name
                || receiver(&self.home, false)? != Some(self.receiver)
            {
                return Err(HostError::Revoked);
            }
            match self.remote_dir.join("private-writer-v1").symlink_metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(denied(SHARED_WRITER)),
            }
            let operation = operation.take().ok_or(HostError::Revoked)?;
            result = Some(operation()?);
            Ok(())
        })?;
        result.ok_or(HostError::Revoked)
    }

    fn records(&self) -> RecordStore {
        RecordStore::new(&self.remote_dir.join("host"))
    }

    /// The place of the instance, and whether the profile lists it.
    fn slot(&self) -> Result<(StoreSlot, bool), HostError> {
        let index = load_profile(&self.remote)?;
        match index.slot(&self.key) {
            Some(slot) => Ok((slot, true)),
            None => Ok((index.slot_for_provisioning(&self.key)?, false)),
        }
    }

    fn instance_dir(&self, slot: StoreSlot) -> Result<PathBuf, HostError> {
        Ok(self
            .remote_dir
            .join(STORE)
            .join(slot.relative_root(&self.key)?))
    }

    fn catalog(&self) -> Result<Option<PersonalUiaCatalog>, HostError> {
        existing(&self.remote_dir.join(STORE).join("catalog"))?
            .map(PersonalUiaCatalog::from_directory)
            .transpose()
    }

    fn target(&self) -> Result<Target, HostError> {
        self.runtime
            .block_on(Target::open_for_lifecycle(
                &self.home,
                &self.device,
                Some(self.key.instance_id.as_str()),
            ))
            .map_err(HostError::Denied)
    }

    fn run(&self, args: &RestoreArgs) -> Result<Value, HostError> {
        let confirm = args.change.confirm.as_deref();
        // Two restores never work on one instance at the same time, and no
        // new assistant takes the place meanwhile. A preview takes no lock.
        let _exclusive = confirm.map(|_| self.provision_lock()).transpose()?;
        let (slot, indexed) = self.slot()?;
        let directory = self.instance_dir(slot)?;
        if let Some(journal) =
            Journal::load(&directory)?.filter(|journal| journal.phase != Phase::Staged)
        {
            // Neither the backup nor its key is needed to go on or back.
            if journal.next.instance != self.key || confirm != Some(journal.id.to_string().as_str())
            {
                return Err(unfinished(journal.id));
            }
            // The confirmation covers a state from before the interruption, so
            // it never starts another attempt.
            return self
                .recover(slot, &directory, journal)?
                .ok_or_else(|| denied(ROLLED_BACK));
        }

        let place = Place::new(&self.home, &args.file)?;
        let (key, _) = place.recovery_key(&self.home, &args.key_file)?;
        let file = place.open()?;
        let verified = bundle::verify(&mut BufReader::new(&file), &key, &mut |_| Ok(()))?;
        let mut source = Source {
            file,
            key,
            verified,
        };
        let (plan, value) = self.with_owner(|| {
            self.plan(
                slot,
                indexed,
                &directory,
                &source.verified,
                args.previous_coordinator_retired,
            )
        })?;
        let target = match plan.mode {
            Mode::Replace => {
                let target = self.target()?;
                let transcript = checkpoint(&target);
                guarded(&target, plan.epoch, pin(&target)?, |_, record| {
                    if Some(record) != plan.current.as_ref() {
                        return Err(changed());
                    }
                    // Rights that cannot be read could not be ended either.
                    let unreadable =
                        retirement::inventory(&target, record, &transcript).unreadable();
                    if unreadable.is_empty() {
                        return Ok(());
                    }
                    Err(HostError::Denied(format!(
                        "Nicht lesbar: {}. Unbekanntes gilt nicht als leer.",
                        unreadable.join(", ")
                    )))
                })?;
                Some(target)
            }
            Mode::Import => None,
        };
        match confirm {
            None => return Ok(value),
            Some(token) if token == plan.token.to_string() => {}
            Some(_) => return Err(denied(INVALID_CONFIRMATION)),
        }
        match target {
            Some(target) => self.replace(&directory, &plan, &target, &mut source),
            None => self.import(&directory, &plan, &mut source),
        }
    }

    /// Decide without writing. The caller holds the guards.
    fn plan(
        &self,
        slot: StoreSlot,
        indexed: bool,
        directory: &Path,
        verified: &Verified,
        previous_retired: bool,
    ) -> Result<(Plan, Value), HostError> {
        let manifest = &verified.manifest;
        let record = &manifest.record;
        if record.instance != self.key
            || record.coordinator_node != self.node
            || record.coordinator_key != self.fingerprint
        {
            return Err(denied(FOREIGN));
        }
        let catalog = self.catalog()?;
        let (current, floor) = match &catalog {
            Some(catalog) => (catalog.read(&self.key)?, catalog.floor(&self.key)?),
            None => (None, None),
        };
        acceptable(manifest, current.as_ref(), floor)?;
        let mode = if indexed { Mode::Replace } else { Mode::Import };
        match mode {
            Mode::Replace if current.is_none() => return Err(HostError::Revoked),
            Mode::Replace => {}
            Mode::Import => {
                if !previous_retired {
                    return Err(denied(PREVIOUS));
                }
                if current.is_some() {
                    return Err(denied(OCCUPIED));
                }
                self.require_free(slot, directory, record)?;
            }
        }
        let epoch = self.records().durable_epoch()?;
        let next = successor(manifest, current.as_ref(), floor, epoch, self.receiver)?;
        let minimum = next.lifecycle.minimum_epoch.ok_or(HostError::Revoked)?;
        let remote = self.remote.metadata()?;
        let member = &self.member;
        let known = floor.map(|floor| {
            (
                floor.coordinator_epoch,
                floor.config_revision,
                floor.retired,
                floor.grant_revision,
            )
        });
        let review = serde_json::to_vec(&(
            "harw.personal-uia.restore/v1",
            (&self.profile_name, remote.dev(), remote.ino()),
            (
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
            ),
            verified.digest,
            known,
            &current,
            epoch,
            self.receiver,
            mode,
            previous_retired,
            &next,
        ))
        .map_err(|_| HostError::Revoked)?;
        let token = ContentDigest::of(&review);
        // The backup keeps the exact definition. Without it the assistant
        // stays paused until the owner installs or updates it.
        let installed = installed_for_setup(&self.config, &record.definition.id)
            .ok()
            .map(|(definition, _)| definition.digest == record.definition.digest);
        let value = json!({
            "version": 1,
            "state": "preview",
            "change": {"action": "restore"},
            "mode": mode,
            "instance_id": self.key.instance_id,
            "bundle_digest": verified.digest,
            "created_at": manifest.created_at,
            "backup": {
                "revision": record.config_revision,
                "epoch": manifest.epoch,
                "grant_revision": manifest.grant_revision,
                "memory_revision": manifest.memory.map(|row| row.revision),
            },
            "installed": {
                "revision": current.as_ref().map(|record| record.config_revision),
                "lifecycle": current.as_ref().map(|record| &record.lifecycle.state),
                "epoch": epoch,
                "floor_revision": floor.map(|floor| floor.config_revision),
                "floor_epoch": floor
                    .map(|floor| floor.coordinator_epoch)
                    .filter(|epoch| *epoch != 0),
                "grant_floor": floor
                    .map(|floor| floor.grant_revision)
                    .filter(|revision| *revision != 0),
            },
            "next_revision": next.config_revision,
            "next_lifecycle": next.lifecycle.state,
            "minimum_epoch": minimum,
            "entries": manifest.entries.len(),
            "not_included": manifest.not_included,
            "open_work": manifest.open_work.as_ref().map(|rows| {
                rows.iter()
                    .map(|row| json!({
                        "work": row.work, "kind": row.kind, "outcome": "outcome_unknown",
                    }))
                    .collect::<Vec<_>>()
            }),
            "definition_installed": installed,
            "rights_restored": false,
            "new_device_grants_required": true,
            "gateway_restart_required": true,
            "confirmation": token,
        });
        Ok((
            Plan {
                mode,
                slot,
                current,
                next,
                minimum,
                epoch,
                token,
            },
            value,
        ))
    }

    /// Never adopt a directory or conversation that is already here. The same
    /// four places are checked before an assistant is created.
    fn require_free(
        &self,
        slot: StoreSlot,
        directory: &Path,
        record: &PersonalUiaRecord,
    ) -> Result<(), HostError> {
        if let Some(root) = existing(directory)? {
            let legacy = slot == StoreSlot::Legacy;
            // A left-over project memory would belong to the restored assistant.
            if has(&root, "grants")?
                || has(&root, PROJECT_PARTS)?
                || !movable(&root, legacy)?.is_empty()
            {
                return Err(denied(OCCUPIED));
            }
        }
        let id = &record.canonical_session;
        let transcript = |root: &Path| TranscriptStore::new(root).transcript_path(id);
        for path in [
            self.records().root().join(format!("{}.json", id.as_str())),
            transcript(&self.remote_dir.join("sessions"))?,
            transcript(&self.profile_sessions)?,
            transcript(&directory.join("transcripts"))?,
        ] {
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(denied(OCCUPIED)),
            }
        }
        Ok(())
    }

    /// Write everything new beside the live state. Sealed values get keys of
    /// their own here, because no local key is part of a backup.
    fn stage(
        &self,
        root: &File,
        plan: &Plan,
        source: &mut Source,
        live: Option<&File>,
        forgotten: &BTreeMap<ContentDigest, NonZeroU64>,
    ) -> Result<(File, Journal), HostError> {
        let work = private_child(root, STAGING)?;
        let new = private_child(&work, NEW)?;
        let Source {
            file,
            key,
            verified,
        } = source;
        let mut stage = Stage {
            root: &new,
            key,
            open: None,
            directories: BTreeSet::new(),
        };
        file.seek(SeekFrom::Start(0))?;
        let again = bundle::verify(&mut BufReader::new(&*file), key, &mut |piece| {
            stage.take(&piece)
        })?;
        if again.digest != verified.digest {
            return Err(changed());
        }
        stage.finish()?;
        if has(&private_child(&new, TRANSCRIPTS)?, ISOLATED)? {
            return Err(storage());
        }
        if let Some(memory) = &verified.memory {
            personal_uia_memory::restore_whole_memory(
                &new,
                live,
                &verified.manifest.record,
                memory,
                key,
                forgotten,
                Timestamp::now(),
            )?;
        }
        let side = private_child(&work, SIDE)?;
        for (kind, bytes) in &verified.sidecars {
            let mut output = open_beneath(
                side.as_fd(),
                Path::new(kind),
                OpenMode::write_create_new(0o600),
            )?;
            output.write_all(bytes)?;
            output.sync_all()?;
        }
        for directory in [&side, &new, &work] {
            directory.sync_all()?;
        }
        let journal = Journal {
            version: 1,
            id: plan.token,
            phase: Phase::Staged,
            mode: plan.mode,
            legacy: plan.slot == StoreSlot::Legacy,
            current: plan.current.clone(),
            next: plan.next.clone(),
            bundle: verified.digest,
            old: Vec::new(),
            // Lock files that arose while staging stay behind.
            new: movable(&new, plan.slot == StoreSlot::Legacy)?,
            grant_revision: verified.manifest.grant_revision,
            forgotten: forgotten.clone(),
            open_work: verified.manifest.open_work.clone(),
            ended: Vec::new(),
            sidecars_kept: Vec::new(),
        };
        journal.save(&work)?;
        Ok((work, journal))
    }

    /// Every reader that exists now stays below the epoch of the new record.
    fn raise_epoch(&self, plan: &Plan) -> Result<NonZeroU64, HostError> {
        let below = NonZeroU64::new(plan.minimum.get() - 1).ok_or(HostError::Revoked)?;
        let records = self.records();
        records.advance_epoch_to(below)?;
        let epoch = records.durable_epoch()?;
        // A gateway that started in between would already reach the minimum.
        if epoch != below {
            return Err(changed());
        }
        Ok(epoch)
    }

    /// End what the restored data brings along, on the record that is current.
    fn deactivate(&self) -> Result<Vec<Value>, HostError> {
        let target = self.target()?;
        let epoch = self.records().durable_epoch()?;
        let transcript = checkpoint(&target);
        guarded(&target, epoch, pin(&target)?, |catalog, record| {
            catalog.with_exact_records(&[record], || {
                retirement::deactivate(&target, catalog, record, epoch, &transcript)
            })
        })
    }

    fn replace(
        &self,
        directory: &Path,
        plan: &Plan,
        target: &Target,
        source: &mut Source,
    ) -> Result<Value, HostError> {
        let current = plan.current.as_ref().ok_or(HostError::Revoked)?;
        let legacy = plan.slot == StoreSlot::Legacy;
        let root = open_private(directory)?;
        let leases = TransferLease::acquire_present(directory, current)?;
        let before = backup::list(&root, legacy)?;
        let memory = personal_uia_memory::whole_memory(&root, current)?;
        // A fact stays forgotten if any side knows that it was.
        let mut forgotten = source.verified.manifest.forgotten.clone();
        let identity = pin(target)?;
        guarded(target, plan.epoch, identity, |catalog, record| {
            let known = catalog.forgotten(&record.instance)?;
            let live = memory.iter().flat_map(|memory| &memory.forgotten);
            for (fact, revision) in known.iter().chain(live) {
                let row = forgotten.entry(*fact).or_insert(*revision);
                *row = (*row).max(*revision);
            }
            catalog.record_forgotten(&record.instance, &forgotten)
        })?;
        discard(directory)?;
        let (work, mut journal) = self
            .stage(&root, plan, source, Some(&root), &forgotten)
            .inspect_err(|_| {
                // The first error counts. The next run discards the rest.
                let _ = discard(directory);
            })?;
        let done = (|| {
            let epoch = self.raise_epoch(plan)?;
            guarded(target, epoch, identity, |catalog, record| {
                let revision = |memory: &Option<personal_uia_memory::WholeMemory>| {
                    memory.as_ref().map(|memory| memory.revision)
                };
                if record != current
                    || backup::list(&root, legacy)? != before
                    || revision(&personal_uia_memory::whole_memory(&root, record)?)
                        != revision(&memory)
                {
                    return Err(changed());
                }
                journal.old = movable(&root, legacy)?;
                journal.phase = Phase::Swapping;
                journal.save(&work)?;
                catalog.begin_restore(Some(record), &plan.next, plan.token)?;
                // The exchange moves the locked file, so this is its last check.
                for lease in &leases {
                    lease.validate()?;
                }
                swap(&root, &work, &journal)
            })?;
            journal.ended = self.deactivate()?;
            journal.save(&work)?;
            guarded(target, epoch, identity, |catalog, record| {
                journal.sidecars_kept =
                    catalog.import_sidecars(record, &source.verified.sidecars)?;
                journal.save(&work)?;
                // This publishes the restored assistant. Until here everything
                // goes back to the state before.
                catalog.complete_restore(&plan.next, plan.token)
            })
        })();
        let Err(cause) = done else {
            return Ok(finish_replace(directory, journal));
        };
        // The stored journal decides, and so does the record, because the last
        // step can have succeeded without its answer.
        match self.resume(plan.slot, directory) {
            Ok(Some(report)) => Ok(report),
            Ok(None) => Err(cause),
            Err(_) => Err(pending(&cause)),
        }
    }

    /// Continue or take back what the stored journal of this instance says.
    fn resume(&self, slot: StoreSlot, directory: &Path) -> Result<Option<Value>, HostError> {
        match Journal::load(directory)? {
            Some(journal) if journal.phase != Phase::Staged => {
                self.recover(slot, directory, journal)
            }
            _ => {
                discard(directory)?;
                Ok(None)
            }
        }
    }

    /// The report of a finished restore, or None after a complete rollback.
    fn recover(
        &self,
        slot: StoreSlot,
        directory: &Path,
        journal: Journal,
    ) -> Result<Option<Value>, HostError> {
        if journal.legacy != (slot == StoreSlot::Legacy) {
            return Err(unfinished(journal.id));
        }
        if journal.mode == Mode::Import {
            return self
                .finish_import(slot, directory, journal)
                .map(Some)
                .map_err(|cause| pending(&cause));
        }
        let published = self
            .with_owner(|| {
                let catalog = self.catalog()?.ok_or(HostError::Revoked)?;
                let root = open_private(directory)?;
                let work = open_private(&directory.join(STAGING))?;
                settle(&catalog, &root, &work, &journal)
            })
            .map_err(|cause| pending(&cause))?;
        if published {
            return Ok(Some(finish_replace(directory, journal)));
        }
        discard(directory)?;
        Ok(None)
    }

    fn provision_lock(&self) -> Result<File, HostError> {
        let lock = open_beneath(
            self.remote.as_fd(),
            Path::new(PROVISION_LOCK),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        if lock.metadata()?.nlink() != 1 || lock.try_lock().is_err() {
            return Err(HostError::Busy(
                "Personal-UIA-Provisionierung ist belegt.".into(),
            ));
        }
        Ok(lock)
    }

    fn import(
        &self,
        directory: &Path,
        plan: &Plan,
        source: &mut Source,
    ) -> Result<Value, HostError> {
        let root = self.with_owner(|| {
            if self.slot()? != (plan.slot, false) {
                return Err(changed());
            }
            self.require_free(plan.slot, directory, &plan.next)?;
            let state = private_child(&self.remote, STORE)?;
            private_child(&state, "catalog")?;
            if plan.slot == StoreSlot::Legacy {
                return Ok(state);
            }
            let relative = plan.slot.relative_root(&self.key)?;
            let name = relative
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or(HostError::Revoked)?;
            let instances = private_child(&state, "instances")?;
            Ok(private_child(&instances, name)?)
        })?;
        let forgotten = source.verified.manifest.forgotten.clone();
        discard(directory)?;
        let (work, mut journal) = self
            .stage(&root, plan, source, None, &forgotten)
            .inspect_err(|_| {
                let _ = discard(directory);
            })?;
        self.raise_epoch(plan)?;
        journal.phase = Phase::Importing;
        journal.save(&work)?;
        self.finish_import(plan.slot, directory, journal)
            .map_err(|cause| pending(&cause))
    }

    /// Every step can be repeated. The fence hides the instance until the end.
    fn finish_import(
        &self,
        slot: StoreSlot,
        directory: &Path,
        mut journal: Journal,
    ) -> Result<Value, HostError> {
        let root = open_private(directory)?;
        let work = open_private(&directory.join(STAGING))?;
        let next = journal.next.clone();
        let done =
            self.with_owner(|| imported(&self.catalog()?.ok_or(HostError::Revoked)?, &journal))?;
        if !done {
            let sidecars = read_sidecars(&directory.join(STAGING).join(SIDE))?;
            let records = self.records();
            let epoch = records.durable_epoch()?;
            journal.sidecars_kept = self.with_owner(|| {
                records
                    .with_stable_epoch(epoch.get(), || {
                        let catalog = self.catalog()?.ok_or(HostError::Revoked)?;
                        catalog.begin_restore(None, &next, journal.id)?;
                        catalog.record_forgotten(&self.key, &journal.forgotten)?;
                        if let Some(revision) = journal.grant_revision {
                            catalog.raise_grant_floor(&self.key, revision)?;
                        }
                        let kept = catalog.import_sidecars(&next, &sidecars)?;
                        private_child(&root, "grants")?;
                        root.sync_all()?;
                        self.list_in_profile(slot)?;
                        place_new(&root, &work, &journal)?;
                        Ok(kept)
                    })
                    .ok_or(HostError::Revoked)?
            })?;
            journal.save(&work)?;
            journal.ended = self.deactivate()?;
            journal.save(&work)?;
            self.with_owner(|| {
                self.catalog()?
                    .ok_or(HostError::Revoked)?
                    .complete_restore(&next, journal.id)
            })?;
        }
        journal.phase = Phase::Published;
        let cleaned = journal.save(&work).and_then(|()| discard(directory));
        Ok(journal.report(cleaned.is_err()))
    }

    /// Add the instance to the profile index like a first publication.
    fn list_in_profile(&self, slot: StoreSlot) -> Result<(), HostError> {
        let index = load_profile(&self.remote)?;
        if let Some(listed) = index.slot(&self.key) {
            return (listed == slot).then_some(()).ok_or(HostError::Revoked);
        }
        if index.slot_for_provisioning(&self.key)? != slot {
            return Err(HostError::Revoked);
        }
        let (file, bytes) = match slot {
            StoreSlot::Legacy => (
                CONFIG_FILE,
                serde_json::to_vec(&Config {
                    version: 1,
                    owner: self.key.scope.clone(),
                    instance: self.key.instance_id.clone(),
                })
                .map_err(|_| storage())?,
            ),
            StoreSlot::Independent => (FLEET_FILE, index.encode_additional(&self.key)?),
        };
        match write_atomic_at_with_outcome(
            self.remote.as_fd(),
            OsStr::new(file),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(storage()),
        }
    }
}

fn read_sidecars(path: &Path) -> Result<Vec<(String, Vec<u8>)>, HostError> {
    let directory = open_private(path)?;
    names(&directory)?
        .into_iter()
        .map(|name| {
            let file = open_beneath(directory.as_fd(), Path::new(&name), OpenMode::read_only())?;
            ensure_private_regular(&file)?;
            let mut bytes = Vec::new();
            (&file)
                .take(bundle::MAX_WHOLE + 1)
                .read_to_end(&mut bytes)?;
            Ok((name, bytes))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use harw_session_host::uia_catalog::LifecycleChange;

    use super::super::{bundle::tests::Vault, retirement::tests::paused_record};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn number(value: u64) -> TestResult<NonZeroU64> {
        Ok(NonZeroU64::new(value).ok_or("zero")?)
    }

    fn manifest(revision: u64, epoch: u64) -> TestResult<Manifest> {
        let mut record = paused_record("assistant")?;
        record.config_revision = number(revision)?;
        Ok(Manifest {
            format: bundle::FORMAT.into(),
            created_at: Timestamp::UNIX_EPOCH,
            record,
            epoch: number(epoch)?,
            entries: Vec::new(),
            sidecars: Vec::new(),
            memory: None,
            grants: Vec::new(),
            grant_revision: None,
            open_work: None,
            forgotten: BTreeMap::new(),
            not_included: Vec::new(),
        })
    }

    fn floor(revision: u64, epoch: u64) -> PersonalUiaFloor {
        PersonalUiaFloor {
            coordinator_epoch: epoch,
            config_revision: revision,
            retired: false,
            restoring: false,
            grant_revision: 0,
        }
    }

    #[test]
    fn a_newer_or_ended_assistant_refuses_an_older_backup() -> TestResult {
        let manifest = manifest(4, 7)?;
        let same = manifest.record.clone();
        acceptable(&manifest, None, None)?;
        acceptable(&manifest, Some(&same), Some(floor(4, 7)))?;
        // Device rights are never restored, so their revision does not count.
        let granted = PersonalUiaFloor {
            grant_revision: 99,
            ..floor(4, 7)
        };
        acceptable(&manifest, Some(&same), Some(granted))?;

        assert!(acceptable(&manifest, None, Some(floor(5, 7))).is_err());
        assert!(acceptable(&manifest, None, Some(floor(4, 8))).is_err());
        let mut other = same.clone();
        other.canonical_session = harw_types::SessionId::try_from_str("another")?;
        assert!(acceptable(&manifest, Some(&other), None).is_err());
        let mut newer = same.clone();
        newer.config_revision = number(5)?;
        assert!(acceptable(&manifest, Some(&newer), None).is_err());
        let mut retired = same;
        retired.config_revision = number(1)?;
        retired.lifecycle.state = PersonalUiaState::Retired;
        assert!(acceptable(&manifest, Some(&retired), None).is_err());
        let gone = PersonalUiaFloor {
            retired: true,
            ..floor(1, 1)
        };
        assert!(acceptable(&manifest, None, Some(gone)).is_err());
        let fenced = PersonalUiaFloor {
            restoring: true,
            ..floor(4, 7)
        };
        assert!(matches!(
            acceptable(&manifest, None, Some(fenced)),
            Err(HostError::Busy(_))
        ));
        Ok(())
    }

    /// A catalog of its own with one paused assistant, and its backup.
    fn installed(vault: &Vault) -> TestResult<(PersonalUiaCatalog, Manifest)> {
        let catalog = PersonalUiaCatalog::open(&vault.path("home"))?;
        let mut active = paused_record("assistant")?;
        active.lifecycle = PersonalUiaLifecycle::default();
        catalog.compare_and_set(None, &active)?;
        let epoch = number(7)?;
        let paused = catalog.change_lifecycle(&active, LifecycleChange::Pause, epoch, None)?;
        catalog.establish_floor(&paused, epoch)?;
        let mut backup = manifest(2, 7)?;
        backup.record = paused;
        Ok((catalog, backup))
    }

    #[test]
    fn a_backup_stays_acceptable_after_a_rollback() -> TestResult {
        let vault = Vault::new()?;
        let (catalog, backup) = installed(&vault)?;
        let paused = &backup.record;
        let before = catalog.floor(&paused.instance)?;
        let host = ContentDigest::of(b"host");
        let next = successor(&backup, Some(paused), before, number(9)?, host)?;
        let id = ContentDigest::of(b"confirmation");
        catalog.begin_restore(Some(paused), &next, id)?;
        let fenced = catalog.floor(&paused.instance)?;
        assert!(acceptable(&backup, Some(paused), fenced).is_err());
        catalog.abandon_restore(paused, id)?;
        assert_eq!(catalog.floor(&paused.instance)?, before);
        acceptable(&backup, Some(paused), before)?;
        catalog.begin_restore(Some(paused), &next, id)?;
        catalog.complete_restore(&next, id)?;
        let after = catalog.floor(&paused.instance)?;
        assert!(acceptable(&backup, Some(&next), after).is_err());
        Ok(())
    }

    #[test]
    fn a_backup_from_before_the_next_gateway_start_can_replace_the_same_state() -> TestResult {
        // The durable epoch is still one below the one the record requires.
        let mut manifest = manifest(4, 7)?;
        manifest.record.lifecycle.host = Some(ContentDigest::of(b"host"));
        manifest.record.lifecycle.minimum_epoch = Some(number(8)?);
        let same = manifest.record.clone();
        acceptable(&manifest, Some(&same), Some(floor(4, 8)))?;
        assert!(acceptable(&manifest, Some(&same), Some(floor(4, 9))).is_err());
        Ok(())
    }

    #[test]
    fn the_restored_record_is_paused_above_everything_known() -> TestResult {
        let manifest = manifest(4, 7)?;
        let host = ContentDigest::of(b"host");
        let mut current = manifest.record.clone();
        current.lifecycle.host = Some(host);
        current.lifecycle.minimum_epoch = Some(number(20)?);
        let next = successor(
            &manifest,
            Some(&current),
            Some(floor(9, 12)),
            number(15)?,
            host,
        )?;
        assert_eq!(next.config_revision.get(), 10);
        assert_eq!(next.lifecycle.state, PersonalUiaState::Paused);
        assert_eq!(next.lifecycle.host, Some(host));
        assert_eq!(next.lifecycle.minimum_epoch, Some(number(21)?));
        assert_eq!(next.canonical_session, manifest.record.canonical_session);
        let fresh = successor(&manifest, None, None, number(1)?, host)?;
        assert_eq!(fresh.config_revision.get(), 5);
        assert_eq!(fresh.lifecycle.minimum_epoch, Some(number(8)?));
        assert!(successor(&manifest, None, None, NonZeroU64::MAX, host).is_err());
        Ok(())
    }

    /// Files of one isolated project. No backup carries them.
    const PROJECT: [&str; 3] = [
        "transcripts/.isolated/a1/talk.jsonl",
        "transcripts/.isolated/routes/talk.route.json",
        "project-parts/a1/fact.md",
    ];

    /// An instance with old data and a staged replacement.
    struct Fixture {
        path: PathBuf,
        root: File,
        work: File,
        journal: Journal,
        vault: Vault,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let vault = Vault::new()?;
            let path = vault.path("instance");
            let root = open_private(&path)?;
            for name in ["transcripts", "grants", ".uia-key-outreach"] {
                private_child(&root, name)?;
                fs::write(path.join(name).join("a"), b"old")?;
            }
            for name in PROJECT {
                let file = path.join(name);
                fs::create_dir_all(file.parent().ok_or("no parent")?)?;
                fs::write(file, b"old")?;
            }
            for name in ["future-store.v3", ".outreach.lock", "outreach-v1.sealed"] {
                fs::write(path.join(name), b"old")?;
            }
            let work = private_child(&root, STAGING)?;
            let new = private_child(&work, NEW)?;
            private_child(&new, "transcripts")?;
            let staged = path.join(STAGING).join(NEW);
            fs::write(staged.join("transcripts/a"), b"new")?;
            fs::write(staged.join("outreach-v1.sealed"), b"new")?;
            fs::write(staged.join("persona-a"), b"new")?;
            fs::write(staged.join(".memory.lock"), b"")?;
            let manifest = manifest(4, 7)?;
            let host = ContentDigest::of(b"host");
            let journal = Journal {
                version: 1,
                id: ContentDigest::of(b"confirmation"),
                phase: Phase::Swapping,
                mode: Mode::Replace,
                legacy: false,
                current: Some(manifest.record.clone()),
                next: successor(&manifest, None, None, number(7)?, host)?,
                bundle: ContentDigest::of(b"bundle"),
                old: movable(&root, false)?,
                new: movable(&new, false)?,
                grant_revision: None,
                forgotten: BTreeMap::new(),
                open_work: None,
                ended: Vec::new(),
                sidecars_kept: Vec::new(),
            };
            journal.save(&work)?;
            Ok(Self {
                path,
                root,
                work,
                journal,
                vault,
            })
        }

        /// Let the journal speak about an installed assistant.
        fn install(&mut self) -> TestResult<PersonalUiaCatalog> {
            let (catalog, backup) = installed(&self.vault)?;
            let paused = &backup.record;
            let host = ContentDigest::of(b"host");
            let known = catalog.floor(&paused.instance)?;
            self.journal.next = successor(&backup, Some(paused), known, number(7)?, host)?;
            self.journal.current = Some(paused.clone());
            self.journal.save(&self.work)?;
            Ok(catalog)
        }

        fn settle(&self, catalog: &PersonalUiaCatalog) -> Result<bool, HostError> {
            settle(catalog, &self.root, &self.work, &self.journal)
        }

        fn read(&self, name: &str) -> Option<Vec<u8>> {
            fs::read(self.path.join(name)).ok()
        }

        fn assert_old(&self) {
            for name in [
                "transcripts/a",
                "grants/a",
                ".uia-key-outreach/a",
                "future-store.v3",
                ".outreach.lock",
                "outreach-v1.sealed",
            ] {
                assert_eq!(self.read(name).as_deref(), Some(&b"old"[..]), "{name}");
            }
            assert!(self.read("persona-a").is_none());
            self.assert_project();
        }

        /// The project is still there, and there is no second copy of it.
        fn assert_project(&self) {
            for name in PROJECT {
                assert_eq!(self.read(name).as_deref(), Some(&b"old"[..]), "{name}");
            }
            for place in [OLD, NEW, ASIDE] {
                let place = self.path.join(STAGING).join(place);
                assert!(!place.join("transcripts/.isolated").exists());
                assert!(!place.join(PROJECT_PARTS).exists());
            }
        }

        /// The last step of an exchange.
        fn carry(&self, old: &File) -> TestResult {
            let replaced = real_directory(old, TRANSCRIPTS)?.ok_or("old transcripts")?;
            let live = real_directory(&self.root, TRANSCRIPTS)?.ok_or("live transcripts")?;
            Ok(shift(&replaced, ISOLATED, &live, ISOLATED)?)
        }
    }

    #[test]
    fn an_exchange_keeps_grants_locks_and_the_replaced_data() -> TestResult {
        let fixture = Fixture::new()?;
        swap(&fixture.root, &fixture.work, &fixture.journal)?;
        for name in ["transcripts/a", "outreach-v1.sealed", "persona-a"] {
            assert_eq!(fixture.read(name).as_deref(), Some(&b"new"[..]), "{name}");
        }
        assert_eq!(fixture.read("grants/a").as_deref(), Some(&b"old"[..]));
        assert!(fixture.read("future-store.v3").is_none());
        assert!(fixture.read(".uia-key-outreach/a").is_none());
        assert!(fixture.read(".memory.lock").is_none());
        fixture.assert_project();
        // The replaced data is never thrown away together with the staging.
        assert!(discard(&fixture.path).is_err());
        shift(
            &fixture.work,
            OLD,
            &fixture.root,
            &fixture.journal.previous(),
        )?;
        discard(&fixture.path)?;
        assert!(fixture.read(STAGING).is_none());
        let kept = fixture.path.join(fixture.journal.previous());
        assert_eq!(fs::read(kept.join("future-store.v3"))?, b"old");
        assert!(!kept.join("transcripts/.isolated").exists());
        assert!(!kept.join(PROJECT_PARTS).exists());
        fixture.assert_project();
        Ok(())
    }

    #[test]
    fn staged_conversations_of_a_project_are_refused_before_any_move() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.path.join(STAGING).join(NEW);
        fs::create_dir(staged.join("transcripts/.isolated"))?;
        assert!(swap(&fixture.root, &fixture.work, &fixture.journal).is_err());
        assert!(!has(&fixture.work, OLD)?);
        fs::remove_dir(staged.join("transcripts/.isolated"))?;
        fixture.assert_old();
        Ok(())
    }

    #[test]
    fn two_copies_of_the_conversations_of_projects_stop_a_rollback() -> TestResult {
        let fixture = Fixture::new()?;
        swap(&fixture.root, &fixture.work, &fixture.journal)?;
        let replaced = fixture.path.join(STAGING).join(OLD).join(TRANSCRIPTS);
        fs::create_dir(replaced.join(ISOLATED))?;
        assert!(unswap(&fixture.root, &fixture.work, &fixture.journal).is_err());
        for name in PROJECT {
            assert_eq!(fixture.read(name).as_deref(), Some(&b"old"[..]), "{name}");
        }
        // Nothing else has moved, so the rollback goes on once this is solved.
        fs::remove_dir(replaced.join(ISOLATED))?;
        unswap(&fixture.root, &fixture.work, &fixture.journal)?;
        fixture.assert_old();
        Ok(())
    }

    #[test]
    fn a_rollback_goes_on_after_its_first_step() -> TestResult {
        let fixture = Fixture::new()?;
        swap(&fixture.root, &fixture.work, &fixture.journal)?;
        let old = private_child(&fixture.work, OLD)?;
        let new = private_child(&fixture.work, NEW)?;
        for _ in 0..2 {
            uncarry(&fixture.root, &old, &new)?;
        }
        assert!(fixture.read(PROJECT[0]).is_none());
        unswap(&fixture.root, &fixture.work, &fixture.journal)?;
        fixture.assert_old();
        Ok(())
    }

    #[test]
    fn an_interruption_at_any_move_returns_the_old_bytes() -> TestResult {
        let moves = {
            let fixture = Fixture::new()?;
            fixture.journal.old.len() + fixture.journal.new.len()
        };
        // After all moves the conversations of projects are carried over.
        for stop in 0..=moves + 1 {
            let fixture = Fixture::new()?;
            let old = private_child(&fixture.work, OLD)?;
            let new = private_child(&fixture.work, NEW)?;
            let away = fixture.journal.old.iter().map(|name| (true, name));
            let back = fixture.journal.new.iter().map(|name| (false, name));
            for (replaced, name) in away.chain(back).take(stop) {
                if replaced {
                    shift(&fixture.root, name, &old, name)?;
                } else {
                    shift(&new, name, &fixture.root, name)?;
                }
            }
            if stop > moves {
                fixture.carry(&old)?;
                fixture.assert_project();
            }
            unswap(&fixture.root, &fixture.work, &fixture.journal)?;
            fixture.assert_old();
            // The rollback itself can be interrupted and repeated.
            unswap(&fixture.root, &fixture.work, &fixture.journal)?;
            fixture.assert_old();
            discard(&fixture.path)?;
            fixture.assert_old();
        }
        Ok(())
    }

    #[test]
    fn a_published_restore_is_only_cleaned_up_even_after_a_change() -> TestResult {
        for phase in [Phase::Swapping, Phase::Published] {
            let mut fixture = Fixture::new()?;
            let catalog = fixture.install()?;
            let next = fixture.journal.next.clone();
            let current = fixture.journal.current.clone().ok_or("no record")?;
            catalog.begin_restore(Some(&current), &next, fixture.journal.id)?;
            swap(&fixture.root, &fixture.work, &fixture.journal)?;
            catalog.complete_restore(&next, fixture.journal.id)?;
            // The command stopped here, and the owner went on.
            let epoch = next.lifecycle.minimum_epoch.ok_or("no epoch")?;
            let resumed = catalog.change_lifecycle(
                &next,
                LifecycleChange::Resume,
                epoch,
                next.lifecycle.host,
            )?;
            fs::write(fixture.path.join("appeared"), b"later")?;

            fixture.journal.phase = phase;
            assert!(fixture.settle(&catalog)?);
            let report = finish_replace(&fixture.path, fixture.journal.clone());
            assert_eq!(report["cleanup_pending"], json!(false));
            assert!(catalog.read(&next.instance)?.as_ref() == Some(&resumed));
            assert_eq!(fixture.read("transcripts/a").as_deref(), Some(&b"new"[..]));
            assert_eq!(fixture.read("appeared").as_deref(), Some(&b"later"[..]));
            assert!(!fixture.path.join(STAGING).exists());
            let kept = fixture.path.join(fixture.journal.previous());
            assert_eq!(fs::read(kept.join("transcripts/a"))?, b"old");
            assert!(!kept.join("transcripts/.isolated").exists());
            fixture.assert_project();
        }
        Ok(())
    }

    #[test]
    fn a_cleanup_that_stopped_halfway_is_repeated() -> TestResult {
        let mut fixture = Fixture::new()?;
        let catalog = fixture.install()?;
        let next = fixture.journal.next.clone();
        let current = fixture.journal.current.clone().ok_or("no record")?;
        catalog.begin_restore(Some(&current), &next, fixture.journal.id)?;
        swap(&fixture.root, &fixture.work, &fixture.journal)?;
        catalog.complete_restore(&next, fixture.journal.id)?;
        shift(
            &fixture.work,
            OLD,
            &fixture.root,
            &fixture.journal.previous(),
        )?;
        // The old data has its final name, but the staging directory remains.
        assert!(fixture.settle(&catalog)?);
        let report = finish_replace(&fixture.path, fixture.journal.clone());
        assert_eq!(report["cleanup_pending"], json!(false));
        assert_eq!(fixture.read("transcripts/a").as_deref(), Some(&b"new"[..]));
        Ok(())
    }

    #[test]
    fn a_rollback_returns_the_record_the_floor_and_the_files() -> TestResult {
        let mut fixture = Fixture::new()?;
        let catalog = fixture.install()?;
        let current = fixture.journal.current.clone().ok_or("no record")?;
        let before = catalog.floor(&current.instance)?;
        catalog.begin_restore(Some(&current), &fixture.journal.next, fixture.journal.id)?;
        swap(&fixture.root, &fixture.work, &fixture.journal)?;
        assert!(!fixture.settle(&catalog)?);
        fixture.assert_old();
        assert!(catalog.read(&current.instance)?.as_ref() == Some(&current));
        assert_eq!(catalog.floor(&current.instance)?, before);
        let stored = Journal::load(&fixture.path)?.ok_or("no journal")?;
        assert_eq!(stored.phase, Phase::Staged);
        Ok(())
    }

    #[test]
    fn a_stop_before_the_fence_leaves_later_changes_alone() -> TestResult {
        let mut fixture = Fixture::new()?;
        let catalog = fixture.install()?;
        let current = fixture.journal.current.clone().ok_or("no record")?;
        // This reaches the revision that the restore would have published.
        let resumed =
            catalog.change_lifecycle(&current, LifecycleChange::Resume, number(7)?, None)?;
        assert_eq!(
            resumed.config_revision,
            fixture.journal.next.config_revision
        );
        fs::write(fixture.path.join("appeared"), b"later")?;
        assert!(!fixture.settle(&catalog)?);
        fixture.assert_old();
        discard(&fixture.path)?;
        assert_eq!(fixture.read("appeared").as_deref(), Some(&b"later"[..]));
        assert!(catalog.read(&current.instance)?.as_ref() == Some(&resumed));
        Ok(())
    }

    #[test]
    fn a_complete_import_stays_complete_after_a_change() -> TestResult {
        let mut fixture = Fixture::new()?;
        let catalog = PersonalUiaCatalog::open(&fixture.vault.path("home"))?;
        fixture.journal.mode = Mode::Import;
        fixture.journal.phase = Phase::Importing;
        let next = fixture.journal.next.clone();
        assert!(!imported(&catalog, &fixture.journal)?);
        catalog.begin_restore(None, &next, fixture.journal.id)?;
        assert!(!imported(&catalog, &fixture.journal)?);
        catalog.complete_restore(&next, fixture.journal.id)?;
        assert!(imported(&catalog, &fixture.journal)?);
        let epoch = next.lifecycle.minimum_epoch.ok_or("no epoch")?;
        catalog.change_lifecycle(&next, LifecycleChange::Resume, epoch, next.lifecycle.host)?;
        assert!(imported(&catalog, &fixture.journal)?);
        Ok(())
    }

    #[test]
    fn a_rollback_moves_files_that_appeared_meanwhile_out_of_the_way() -> TestResult {
        let fixture = Fixture::new()?;
        let old = private_child(&fixture.work, OLD)?;
        shift(&fixture.root, "future-store.v3", &old, "future-store.v3")?;
        fs::write(fixture.path.join("future-store.v3"), b"foreign")?;
        fs::write(fixture.path.join("appeared"), b"foreign")?;
        unswap(&fixture.root, &fixture.work, &fixture.journal)?;
        fixture.assert_old();
        assert!(fixture.read("appeared").is_none());
        let aside = fixture.path.join(STAGING).join(ASIDE);
        assert_eq!(fs::read(aside.join("appeared"))?, b"foreign");
        Ok(())
    }

    #[test]
    fn an_import_goes_on_where_it_stopped() -> TestResult {
        let fixture = Fixture::new()?;
        for name in ["transcripts", ".uia-key-outreach"] {
            fs::remove_dir_all(fixture.path.join(name))?;
        }
        fs::remove_file(fixture.path.join("outreach-v1.sealed"))?;
        let new = private_child(&fixture.work, NEW)?;
        shift(&new, "persona-a", &fixture.root, "persona-a")?;
        for _ in 0..2 {
            place_new(&fixture.root, &fixture.work, &fixture.journal)?;
            assert_eq!(fixture.read("transcripts/a").as_deref(), Some(&b"new"[..]));
        }
        // A name on both sides belongs to somebody else.
        fs::write(fixture.path.join(STAGING).join(NEW).join("persona-a"), b"x")?;
        assert!(place_new(&fixture.root, &fixture.work, &fixture.journal).is_err());
        Ok(())
    }

    #[test]
    fn a_journal_names_only_direct_entries_and_reports_unknown_work() -> TestResult {
        let fixture = Fixture::new()?;
        let stored = Journal::load(&fixture.path)?.ok_or("no journal")?;
        assert_eq!(stored.id, fixture.journal.id);
        assert_eq!(stored.old, fixture.journal.old);
        let mut journal = fixture.journal.clone();
        journal.open_work = Some(vec![WorkRow {
            work: "elsewhere".into(),
            kind: retirement::WorkKind::Cycle,
            state: retirement::OpenWorkState::Running,
            attempt: 1,
        }]);
        journal.ended = vec![
            json!({"work": "queued", "kind": "cycle", "outcome": "cancelled"}),
            json!({"work": "started", "kind": "cycle", "outcome": "outcome_unknown"}),
        ];
        let report = journal.report(false);
        assert_eq!(report["outcome_unknown"], json!(["started", "elsewhere"]));
        assert_eq!(report["lifecycle"], json!(PersonalUiaState::Paused));
        assert_eq!(report["new_device_grants_required"], json!(true));

        journal.new.push("../catalog".into());
        journal.save(&fixture.work)?;
        assert!(Journal::load(&fixture.path).is_err());
        Ok(())
    }

    #[test]
    fn staged_files_are_private_and_never_replace_another() -> TestResult {
        let vault = Vault::new()?;
        let root = open_private(&vault.path("instance"))?;
        let place = Place::new(&vault.path("home"), &vault.path("backups").join("one"))?;
        let (key, _) = place.recovery_key(&vault.path("home"), &vault.path("keys").join("key"))?;
        let mut stage = Stage {
            root: &root,
            key: &key,
            open: None,
            directories: BTreeSet::new(),
        };
        let piece = |first, last, bytes| Piece {
            path: "jobs/records/a.json",
            kind: EntryKind::Plain,
            first,
            last,
            bytes,
        };
        stage.take(&piece(true, false, b"one"))?;
        stage.take(&piece(false, true, b"two"))?;
        assert!(stage.take(&piece(true, true, b"again")).is_err());
        stage.finish()?;
        let file = vault.path("instance").join("jobs/records/a.json");
        assert_eq!(fs::read(&file)?, b"onetwo");
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
