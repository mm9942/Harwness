//! Change of the key of a memory store and its encrypted backup. Only the
//! local operator reaches this. A backup is one file under a recovery key that
//! the operator keeps apart. It contains neither a seed of the local custodian
//! nor any right, and it fits only the same store of the same assistant.
//!
//! The payload is the whole state, so later fields travel by themselves. A
//! state with an unknown field is refused and never written back without it.
//! Temporary chats store nothing. Named facts of the first memory form, the
//! Persona and transcripts are other stores and are not part of a backup.

use std::{
    collections::BTreeMap,
    os::fd::AsFd as _,
    path::{Component, PathBuf},
};

use harw_fsutil::{ensure_owned_directory, entry_type_at, open_dir_nofollow, unlink_at};
use harw_secrets::SecretRecord;

use super::{
    super::{
        custody::{self, RecoveryKey},
        storage::same_identity,
    },
    model::{Record, Space, Withdrawn},
    mutations::{Outcome, increment},
    *,
};

/// The only format of a memory backup.
const FORMAT: &str = "harw.memory-backup/v1";
const PURPOSE: &str = "memory-backup";

const NOT_READABLE: &str = "Der vorhandene Speicher ist nicht lesbar und wird nicht ersetzt.";
const EMPTY: &str = "Dieser Speicher enthält noch nichts.";
const OTHER_VERSION: &str =
    "Diese Sicherung stammt aus einer anderen Fassung und bleibt unverändert.";
const OTHER_STORE: &str =
    "Diese Sicherung gehört zu einem anderen Speicher, Assistenten oder Gerät.";
const DAMAGED: &str =
    "Die Sicherung ist beschädigt oder der Wiederherstellungsschlüssel passt nicht.";
const MISSING: &str = "Diese Sicherung gibt es nicht.";
const PLACE: &str = "Gib einen absoluten Pfad in einem vorhandenen eigenen Ordner an, in den sonst niemand schreiben kann.";
const TAKEN: &str = "Diese Datei gibt es schon. Sie wird nicht überschrieben.";
const INSIDE_HOME: &str =
    "Der Wiederherstellungsschlüssel muss außerhalb des Harwness-Verzeichnisses liegen.";
const TOGETHER: &str =
    "Sicherung und Wiederherstellungsschlüssel müssen in getrennten Ordnern liegen.";
const PRIVATE: &str = "Der private Speicher wird nur mit --include-private gesichert.";
const DIFFERENT: &str =
    "Ein gleichnamiger Speicher ist hier anders eingerichtet. Es wurde nichts geändert.";
const TOO_MUCH: &str = "Sicherung und vorhandener Speicher überschreiten zusammen die Grenzen. Es wurde nichts geändert.";
const TOO_LARGE: &str = "Der Speicher ist für eine Sicherung zu groß.";
const NOT_WRITTEN: &str = "Die Sicherung konnte nicht geschrieben und geprüft werden.";

/// Settled one by one in `merge`. Every other field of a state, also one that
/// does not exist yet, is completed from the backup.
const SETTLED: [&str; 12] = [
    "version",
    "namespace",
    "revision",
    "previous",
    "follows",
    "retired",
    "spaces",
    "grants",
    "clients",
    "instance_grants",
    "receipts",
    "remote",
];

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum CustodyCommand {
    /// Schlüsselgeneration und Umfang ohne Inhalte anzeigen.
    Status {
        /// Den gemeinsamen Speicher aller eigenen Assistenten statt des eigenen.
        #[arg(long)]
        shared_store: bool,
    },
    /// Alles unter einem neuen Schlüssel versiegeln und den alten danach entfernen.
    Rotate {
        /// Den gemeinsamen Speicher aller eigenen Assistenten statt des eigenen.
        #[arg(long)]
        shared_store: bool,
    },
}

impl CustodyCommand {
    pub(super) fn shared_store(&self) -> bool {
        match self {
            Self::Status { shared_store } | Self::Rotate { shared_store } => *shared_store,
        }
    }
}

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum Command {
    /// Einmalig einen Wiederherstellungsschlüssel als neue Datei anlegen. Er wird nie angezeigt.
    CreateRecoveryKey {
        /// Neue Datei außerhalb des Harwness-Verzeichnisses.
        #[arg(long)]
        key_file: PathBuf,
    },
    /// Eine neue Sicherungsdatei schreiben. Der Speicher bleibt unverändert.
    Create {
        /// Neue Datei, nicht im Ordner des Wiederherstellungsschlüssels.
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Auch lokale Gesprächsschritte sichern, die keinen Eintrag verwenden.
        #[arg(long)]
        include_turns: bool,
        /// Erforderlich für den privaten Speicher.
        #[arg(long)]
        include_private: bool,
        /// Den gemeinsamen Speicher aller eigenen Assistenten statt des eigenen.
        #[arg(long)]
        shared_store: bool,
    },
    /// Eine Sicherung vollständig prüfen, ohne etwas zu ändern.
    Verify {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Den gemeinsamen Speicher aller eigenen Assistenten statt des eigenen.
        #[arg(long)]
        shared_store: bool,
    },
    /// Eine Sicherung zurückholen. Alle Freigaben enden, neuere Löschungen bleiben.
    Restore {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Den gemeinsamen Speicher aller eigenen Assistenten statt des eigenen.
        #[arg(long)]
        shared_store: bool,
    },
}

impl Command {
    pub(super) fn shared_store(&self) -> bool {
        match self {
            Self::CreateRecoveryKey { .. } => false,
            Self::Create { shared_store, .. }
            | Self::Verify { shared_store, .. }
            | Self::Restore { shared_store, .. } => *shared_store,
        }
    }

    pub(super) fn uses_store(&self) -> bool {
        matches!(self, Self::Create { .. } | Self::Restore { .. })
    }

    pub(super) fn restores(&self) -> bool {
        matches!(self, Self::Restore { .. })
    }
}

fn denied(text: &str) -> HostError {
    HostError::Denied(text.into())
}

/// A store that cannot be read may still hold something newer.
pub(super) fn unreadable(error: HostError) -> HostError {
    match error {
        HostError::Busy(_) => error,
        _ => denied(NOT_READABLE),
    }
}

/// Readable without the key, but part of what the seal authenticates.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    namespace: ContentDigest,
    revision: u64,
    created_at: Timestamp,
    /// Digest of the clear payload.
    state: ContentDigest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    header: Header,
    sealed: SecretRecord,
}

impl Header {
    fn scope(&self) -> Result<ContentDigest, HostError> {
        digest(&("uia-memory-backup/v1", self))
    }
}

fn store_digest(namespace: &Namespace) -> Result<ContentDigest, HostError> {
    digest(&("uia-memory-backup-namespace/v1", namespace))
}

/// Extent of a store or backup without any name or text.
#[derive(Serialize)]
pub(super) struct Counts {
    spaces: usize,
    records: usize,
    forgotten: usize,
    turns: usize,
    /// Known only while the backup is made. Those records are contained as
    /// forgotten ones.
    derived_left_out: Option<usize>,
    turns_left_out: Option<usize>,
}

impl Counts {
    fn of(state: &State) -> Self {
        let records = state
            .spaces
            .values()
            .flat_map(|space| space.records.values());
        let (live, forgotten): (Vec<_>, Vec<_>) = records.partition(|row| row.value.is_some());
        Self {
            spaces: state.spaces.len(),
            records: live.len(),
            forgotten: forgotten.len(),
            turns: state.turns.len(),
            derived_left_out: None,
            turns_left_out: None,
        }
    }
}

/// A checked backup. The sealed values inside are still under the recovery key.
pub(super) struct Section {
    /// Digest of the exact file.
    pub digest: ContentDigest,
    pub revision: u64,
    pub created_at: Timestamp,
    state: State,
}

/// The state of one store as a backup file. It leaves without any right.
pub(super) fn export_section(
    instance: &File,
    namespace: &Namespace,
    mut state: State,
    turns: bool,
    key: &RecoveryKey,
    now: Timestamp,
) -> Result<(Vec<u8>, Counts), HostError> {
    if state.revision == 0 {
        return Err(denied(EMPTY));
    }
    let ended = state.withdraw_all(now)?;
    let mut left_out = ended.turns;
    if !turns {
        left_out += std::mem::take(&mut state.turns).len();
    }
    let purpose = namespace.purpose();
    let (state, _) = store::reseal(&state, &mut |sealed| {
        custody::export(instance, &purpose, &sealed, key)
    })?;
    let counts = Counts {
        derived_left_out: Some(ended.derived),
        turns_left_out: Some(left_out),
        ..Counts::of(&state)
    };
    let mut value = serde_json::to_value(&state).map_err(|_| unavailable())?;
    end_automatic_recall(&mut value);
    let payload = Zeroizing::new(serde_json::to_vec(&value).map_err(|_| unavailable())?);
    let header = Header {
        format: FORMAT.into(),
        namespace: store_digest(namespace)?,
        revision: state.revision,
        created_at: now,
        state: ContentDigest::of(&payload),
    };
    let sealed = key.seal(PURPOSE, header.scope()?.as_bytes(), &payload)?;
    let bytes = serde_json::to_vec(&Document { header, sealed }).map_err(|_| unavailable())?;
    if bytes.len() > store::MAX_FRAME {
        return Err(HostError::Busy(TOO_LARGE.into()));
    }
    Ok((bytes, counts))
}

/// Check a backup of exactly this store completely. Changes nothing.
pub(super) fn import_section(
    namespace: &Namespace,
    bytes: &[u8],
    key: &RecoveryKey,
) -> Result<Section, HostError> {
    if bytes.len() > store::MAX_FRAME {
        return Err(denied(DAMAGED));
    }
    let Document { header, sealed } = serde_json::from_slice(bytes).map_err(|error| {
        denied(if error.is_data() {
            OTHER_VERSION
        } else {
            DAMAGED
        })
    })?;
    if header.format != FORMAT {
        return Err(denied(OTHER_VERSION));
    }
    if header.namespace != store_digest(namespace)? {
        return Err(denied(OTHER_STORE));
    }
    let payload = key
        .open(PURPOSE, header.scope()?.as_bytes(), &sealed)
        .map_err(|_| denied(DAMAGED))?;
    if ContentDigest::of(&payload) != header.state {
        return Err(denied(DAMAGED));
    }
    let state: State = serde_json::from_slice(&payload).map_err(|_| denied(OTHER_VERSION))?;
    if state.revision != header.revision || !state.valid(namespace) || !without_rights(&state) {
        return Err(denied(OTHER_VERSION));
    }
    let purpose = namespace.purpose();
    store::reseal(&state, &mut |sealed| {
        key.check(&purpose, &sealed).map_err(|_| denied(DAMAGED))?;
        Ok(sealed)
    })?;
    for (name, space) in &state.spaces {
        for (fact, record) in &space.records {
            let Some(value) = &record.value else { continue };
            let selector = RecordSelector {
                space: name.clone(),
                fact: fact.clone(),
            };
            let scope = namespace.record_scope(&selector, record.revision)?;
            let body = key
                .open(&purpose, scope.as_bytes(), &value.sealed)
                .map_err(|_| denied(DAMAGED))?;
            // A mounted fact seals only its reference.
            if space.external.is_none() && ContentDigest::of(&body) != value.digest {
                return Err(denied(DAMAGED));
            }
        }
    }
    Ok(Section {
        digest: ContentDigest::of(bytes),
        revision: header.revision,
        created_at: header.created_at,
        state,
    })
}

fn without_rights(state: &State) -> bool {
    state.grants.is_empty()
        && state.clients.is_empty()
        && state.instance_grants.is_empty()
        && state.receipts.is_empty()
        && state.candidates.is_empty()
        && state.saved.is_empty()
        && state.remote.slots() == 0
        && state.previous.is_none()
        && state.follows.is_none()
        && state
            .spaces
            .values()
            .flat_map(|space| space.records.values())
            .filter_map(|record| record.value.as_ref())
            .all(|value| value.origins.is_empty())
}

/// The pin or default itself only narrows and stays. Without it a
/// conversation could use more than before.
fn end_automatic_recall(state: &mut Value) {
    for field in ["presets", "pins"] {
        let rows = state.get_mut(field).and_then(Value::as_object_mut);
        for row in rows.into_iter().flat_map(|rows| rows.values_mut()) {
            if let Some(row) = row.as_object_mut() {
                row.remove("automatic_recall");
            }
        }
    }
}

/// One entry of a directory that only the operator can change.
struct Place {
    directory: File,
    parent: PathBuf,
    name: String,
}

fn place(path: &Path) -> Result<Place, HostError> {
    let refused = || denied(PLACE);
    // The report names the path, so the whole path must be text.
    if !path.is_absolute()
        || path.to_str().is_none()
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(refused());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(refused)?
        .to_owned();
    let parent = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .ok_or_else(refused)?;
    let directory = File::from(open_dir_nofollow(&parent).map_err(|_| refused())?);
    ensure_owned_directory(&directory).map_err(|_| refused())?;
    Ok(Place {
        directory,
        parent,
        name,
    })
}

impl Place {
    fn name(&self) -> &Path {
        Path::new(&self.name)
    }

    fn require_free(&self) -> Result<(), HostError> {
        if entry_type_at(self.directory.as_fd(), self.name())?.is_some() {
            return Err(denied(TAKEN));
        }
        Ok(())
    }
}

/// A copy of the home must never contain the key of its own backup.
fn key_place(context: &Context<'_>, path: &Path) -> Result<Place, HostError> {
    let place = place(path)?;
    if place.parent.starts_with(context.home.canonicalize()?) {
        return Err(denied(INSIDE_HOME));
    }
    Ok(place)
}

fn recovery_key(
    context: &Context<'_>,
    key_file: &Path,
    backup: &Place,
) -> Result<RecoveryKey, HostError> {
    let place = key_place(context, key_file)?;
    if same_identity(&place.directory, &backup.directory)? {
        return Err(denied(TOGETHER));
    }
    RecoveryKey::load(&place.directory, place.name())
}

pub(super) struct Loaded {
    pub section: Section,
    key: RecoveryKey,
}

/// Read and check the backup that this command names.
pub(super) fn load(
    context: &Context<'_>,
    namespace: &Namespace,
    command: &Command,
) -> Result<Loaded, HostError> {
    let (Command::Verify { file, key_file, .. } | Command::Restore { file, key_file, .. }) =
        command
    else {
        return Err(unavailable());
    };
    let place = place(file)?;
    let key = recovery_key(context, key_file, &place)?;
    let bytes = store::read_file(&place.directory, &place.name, store::MAX_FRAME)?
        .ok_or_else(|| denied(MISSING))?;
    let section = import_section(namespace, &bytes, &key)?;
    Ok(Loaded { section, key })
}

fn mutation(args: &SpaceArgs) -> Result<&str, HostError> {
    args.mutation_id
        .as_deref()
        .filter(|id| valid_fact_name(id))
        .ok_or_else(unavailable)
}

fn require_confirmed(args: &SpaceArgs, token: &str) -> Result<(), HostError> {
    if args.confirm.as_ref().is_some_and(|value| value != token) {
        return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
    }
    Ok(())
}

/// The two operations that never open the store of the assistant.
pub(super) fn detached(
    context: &Context<'_>,
    namespace: &Namespace,
    args: &SpaceArgs,
    confirmation_scope: ContentDigest,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<Value, HostError> {
    let context = &context.installed()?;
    let Action::Backup(command) = &args.action else {
        return Err(unavailable());
    };
    let Command::CreateRecoveryKey { key_file } = command else {
        let section = load(context, namespace, command)?.section;
        recheck()?;
        return Ok(json!({
            "state": "verified", "instance": context.catalog.instance.instance_id.as_str(),
            "device": context.member.device.as_str(), "mode": args.mode,
            "operation": args.action, "backup_revision": section.revision,
            "backup_created_at": section.created_at, "counts": Counts::of(&section.state),
            "store_unchanged": true,
        }));
    };
    let id = mutation(args)?;
    let place = key_place(context, key_file)?;
    place.require_free()?;
    let token = digest(&(
        "uia-memory-recovery-key-review/v1",
        &context.identity,
        id,
        &args.action,
        confirmation_scope,
    ))?
    .to_string();
    require_confirmed(args, &token)?;
    let mut report = json!({
        "state": "preview", "instance": context.catalog.instance.instance_id.as_str(),
        "device": context.member.device.as_str(), "mode": args.mode, "operation": args.action,
        "mutation_id": id, "details": {"key_shown": false, "store_unchanged": true},
    });
    recheck()?;
    if args.confirm.is_none() {
        report["confirmation"] = json!(token);
        return Ok(report);
    }
    RecoveryKey::create(&place.directory, place.name())?;
    RecoveryKey::load(&place.directory, place.name())?;
    report["state"] = json!("applied");
    Ok(report)
}

/// Write one new backup file. The store is only read and gets no receipt. A
/// repeated confirmation finds the file and refuses.
pub(super) fn create(
    context: &Context<'_>,
    namespace: &Namespace,
    store: &store::Store<'_>,
    state: State,
    args: &SpaceArgs,
    confirmation_scope: ContentDigest,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<Value, HostError> {
    let context = &context.installed()?;
    let Action::Backup(Command::Create {
        file,
        key_file,
        include_turns,
        include_private,
        ..
    }) = &args.action
    else {
        return Err(unavailable());
    };
    let id = mutation(args)?;
    if namespace.mode == Mode::Private && !include_private {
        return Err(denied(PRIVATE));
    }
    let target = place(file)?;
    target.require_free()?;
    let key = recovery_key(context, key_file, &target)?;
    let revision = state.revision;
    let token = digest(&(
        "uia-space-backup-review/v1",
        namespace,
        &context.identity,
        id,
        &args.action,
        confirmation_scope,
        revision,
        store.head(),
    ))?
    .to_string();
    require_confirmed(args, &token)?;
    let (bytes, counts) = export_section(
        context.instance,
        namespace,
        state,
        *include_turns,
        &key,
        context.now,
    )?;
    let mut report = json!({
        "state": "preview", "instance": context.catalog.instance.instance_id.as_str(),
        "device": context.member.device.as_str(), "mode": args.mode, "operation": args.action,
        "mutation_id": id, "backup_revision": revision,
        "details": {
            "counts": counts, "own_store_included": !namespace.shared,
            "shared_store_included": namespace.shared, "rights_included": false,
            "store_unchanged": true,
        },
    });
    store.current()?;
    recheck()?;
    if args.confirm.is_none() {
        report["confirmation"] = json!(token);
        return Ok(report);
    }
    custody::write_new(&target.directory, target.name(), &bytes)
        .map_err(|_| HostError::Storage(NOT_WRITTEN.into()))?;
    let checked = store::read_file(&target.directory, &target.name, store::MAX_FRAME)
        .and_then(|found| {
            found
                .filter(|found| *found == bytes)
                .ok_or_else(unavailable)
        })
        .and_then(|found| import_section(namespace, &found, &key));
    if checked.is_err() {
        // Only the file that was written just now. It is no usable backup.
        let _ = unlink_at(target.directory.as_fd(), target.name())
            .and_then(|()| target.directory.sync_all());
        return Err(HostError::Storage(NOT_WRITTEN.into()));
    }
    report["state"] = json!("applied");
    Ok(report)
}

/// Generation of the key and extent of the store, without any content.
pub(super) fn custody_status(
    context: &Context<'_>,
    namespace: &Namespace,
    state: &State,
) -> Result<Value, HostError> {
    let keys = custody::generations(context.instance, &namespace.purpose())?;
    Ok(json!({
        "mode": namespace.mode, "shared_store": namespace.shared, "revision": state.revision,
        "key_generation": keys.as_ref().map(|keys| keys.current),
        "unfinished": keys.as_ref().map(|keys| !keys.older.is_empty()),
        "counts": Counts::of(state), "custody": "local_hpke_v3",
    }))
}

/// Outcome of a change of the key. It has no time limit.
pub(super) fn review((current, target, values): (u32, u32, usize)) -> Outcome {
    Outcome {
        record_revision: None,
        deadline: Timestamp::MAX,
        details: json!({
            "current_generation": current, "next_generation": target, "sealed_values": values,
            "contents_unchanged": true, "grants_unchanged": true,
        }),
    }
}

#[derive(Default)]
struct Tally {
    restored: usize,
    replaced: usize,
    kept_newer: usize,
    kept_forgotten: usize,
}

/// Which of two rows of one fact stays.
enum Choice {
    Current,
    Backup,
    /// The text of the backup under a revision above the current one.
    Renumbered(NonZeroU64),
}

/// A revision never goes down, because it fences repeated device requests.
fn choose(current: &Record, backup: &Record, tally: &mut Tally) -> Result<Choice, HostError> {
    match (&current.value, &backup.value) {
        (None, saved) if current.revision >= backup.revision => {
            tally.kept_forgotten += usize::from(saved.is_some());
            Ok(Choice::Current)
        }
        (None, saved) => {
            tally.restored += usize::from(saved.is_some());
            Ok(Choice::Backup)
        }
        // A backup lists a derived fact as forgotten under its next revision.
        // Text that was written under this same revision later is no such fact.
        (Some(_), None)
            if (backup.revision, backup.updated) >= (current.revision, current.updated) =>
        {
            tally.replaced += 1;
            Ok(Choice::Backup)
        }
        (Some(_), None) => {
            tally.kept_newer += 1;
            Ok(Choice::Current)
        }
        (Some(here), Some(saved)) => {
            if here.digest != saved.digest {
                tally.replaced += 1;
            } else if backup.revision <= current.revision {
                return Ok(Choice::Current);
            }
            if backup.revision > current.revision {
                Ok(Choice::Backup)
            } else {
                increment(current.revision.get()).map(Choice::Renumbered)
            }
        }
    }
}

/// The body is bound to its revision, so another one needs a new seal.
fn renumber(
    context: &Context<'_>,
    namespace: &Namespace,
    selector: &RecordSelector,
    record: &mut Record,
    revision: NonZeroU64,
) -> Result<(), HostError> {
    let purpose = namespace.purpose();
    let old = namespace.record_scope(selector, record.revision)?;
    let new = namespace.record_scope(selector, revision)?;
    let value = record.value.as_mut().ok_or_else(unavailable)?;
    let sealed = serde_json::to_vec(&value.sealed).map_err(|_| unavailable())?;
    let body = custody::open(context.instance, &purpose, old.as_bytes(), &sealed)?;
    let sealed = custody::seal(context.instance, &purpose, new.as_bytes(), &body)?;
    value.sealed = serde_json::from_slice(&sealed).map_err(|_| unavailable())?;
    Ok(())
}

fn merge_spaces(
    context: &Context<'_>,
    current: &mut State,
    saved: BTreeMap<String, Space>,
    commit: bool,
) -> Result<Tally, HostError> {
    let namespace = current.namespace.clone();
    let live = |row: &Record| usize::from(row.value.is_some());
    let mut tally = Tally::default();
    for (name, space) in &current.spaces {
        for (fact, row) in &space.records {
            let known = saved
                .get(name)
                .is_some_and(|saved| saved.records.contains_key(fact));
            if !known {
                tally.kept_newer += live(row);
            }
        }
    }
    for (name, backup) in saved {
        let Some(space) = current.spaces.get_mut(&name) else {
            tally.restored += backup.records.values().map(live).sum::<usize>();
            current.spaces.insert(name, backup);
            continue;
        };
        match (&space.external, &backup.external) {
            // The source lies outside. Its present reference is the valid one.
            (Some(_), Some(_)) => continue,
            (None, None) if space.shared == backup.shared => {}
            _ => return Err(denied(DIFFERENT)),
        }
        for (fact, mut row) in backup.records {
            let Some(here) = space.records.get(&fact) else {
                tally.restored += live(&row);
                space.records.insert(fact, row);
                continue;
            };
            match choose(here, &row, &mut tally)? {
                Choice::Current => continue,
                Choice::Backup => {}
                Choice::Renumbered(revision) => {
                    if commit {
                        let selector = RecordSelector {
                            space: name.clone(),
                            fact: fact.clone(),
                        };
                        renumber(context, &namespace, &selector, &mut row, revision)?;
                    }
                    row.revision = revision;
                }
            }
            space.records.insert(fact, row);
        }
    }
    Ok(tally)
}

/// Complete every field that is not settled one by one. What exists now wins,
/// except in a store that never held anything.
fn complete(current: &mut Value, saved: Value, fresh: bool) -> Result<(), HostError> {
    let (Some(current), Value::Object(saved)) = (current.as_object_mut(), saved) else {
        return Err(unavailable());
    };
    for (name, value) in saved {
        if SETTLED.contains(&name.as_str()) {
            continue;
        }
        let Some(here) = current.get_mut(&name).filter(|_| !fresh) else {
            current.insert(name, value);
            continue;
        };
        if let (Value::Object(here), Value::Object(value)) = (here, value) {
            for (key, row) in value {
                here.entry(key).or_insert(row);
            }
        }
    }
    Ok(())
}

/// The state after a restore. No right of either side survives. A preview
/// creates no key and its state is never published.
pub(super) fn merge(
    context: &Context<'_>,
    namespace: &Namespace,
    mut current: State,
    loaded: Loaded,
    next: NonZeroU64,
    commit: bool,
) -> Result<(State, Outcome), HostError> {
    let Loaded { section, key } = loaded;
    let mut saved = section.state;
    if commit {
        let purpose = namespace.purpose();
        saved = store::reseal(&saved, &mut |sealed| {
            custody::import(context.instance, &purpose, &sealed, &key)
        })?
        .0;
    }
    let replaced = current.revision;
    let ended = if replaced > 0 {
        current.withdraw_all(context.now)?
    } else {
        Withdrawn::default()
    };
    let turns = current.turns.len();
    let spaces = std::mem::take(&mut saved.spaces);
    let tally = merge_spaces(context, &mut current, spaces, commit)?;
    let mut merged = serde_json::to_value(&current).map_err(|_| unavailable())?;
    let saved = serde_json::to_value(&saved).map_err(|_| unavailable())?;
    complete(&mut merged, saved, replaced == 0)?;
    end_automatic_recall(&mut merged);
    let mut state: State = serde_json::from_value(merged).map_err(|_| unavailable())?;
    state.revision = next.get() - 1;
    state.retired = state.revision;
    if !state.valid(namespace) {
        return Err(HostError::Busy(TOO_MUCH.into()));
    }
    state.follows = Some(replaced);
    let details = json!({
        "current_revision": replaced, "backup_revision": section.revision,
        "backup_created_at": section.created_at,
        "replaces_newer_store": replaced > section.revision,
        "restored": tally.restored, "replaced": tally.replaced,
        "kept_newer": tally.kept_newer, "kept_forgotten": tally.kept_forgotten,
        "restored_turns": state.turns.len() - turns,
        "retired_derived": ended.derived, "retired_turns": ended.turns,
        "rights_restored": false,
    });
    let outcome = Outcome {
        record_revision: None,
        deadline: Timestamp::MAX,
        details,
    };
    Ok((state, outcome))
}

/// What a backup of the whole assistant must know about its own hosted store.
pub(crate) struct WholeMemory {
    pub(crate) revision: u64,
    /// Opaque commitment of each forgotten fact and its revision.
    pub(crate) forgotten: BTreeMap<ContentDigest, NonZeroU64>,
}

fn commitment(namespace: &Namespace, space: &str, fact: &str) -> Result<ContentDigest, HostError> {
    digest(&("uia-space-forgotten/v1", namespace, space, fact))
}

/// The own hosted store under a shared lock. None = nothing was ever stored.
fn hosted_state(instance: &File, namespace: &Namespace) -> Result<Option<State>, HostError> {
    let mut store = store::Store::open(instance, namespace, false)?;
    let state = store.read()?;
    store.current()?;
    Ok((state.revision > 0).then_some(state))
}

/// Reads only. The caller holds the guards of the backup or restore.
pub(crate) fn whole_memory(
    instance: &File,
    record: &PersonalUiaRecord,
) -> Result<Option<WholeMemory>, HostError> {
    let namespace = Namespace::hosted(record)?;
    let Some(state) = hosted_state(instance, &namespace)? else {
        return Ok(None);
    };
    let due = state.due(Timestamp::now());
    let mut forgotten = BTreeMap::new();
    for (space, row) in &state.spaces {
        for (fact, record) in &row.records {
            let selector = RecordSelector {
                space: space.clone(),
                fact: fact.clone(),
            };
            // One past its end is gone too, even before its removal. It keeps
            // its revision, so a later text of the same fact stays.
            if record.value.is_none() || due.contains(&selector) {
                forgotten.insert(commitment(&namespace, space, fact)?, record.revision);
            }
        }
    }
    Ok(Some(WholeMemory {
        revision: state.revision,
        forgotten,
    }))
}

/// The own hosted store as a section without any right, and its revision.
pub(crate) fn export_whole_memory(
    instance: &File,
    record: &PersonalUiaRecord,
    key: &RecoveryKey,
    now: Timestamp,
) -> Result<Option<(Vec<u8>, u64)>, HostError> {
    let namespace = Namespace::hosted(record)?;
    let Some(state) = hosted_state(instance, &namespace)? else {
        return Ok(None);
    };
    let revision = state.revision;
    let (bytes, _) = export_section(instance, &namespace, state, false, key, now)?;
    Ok(Some((bytes, revision)))
}

/// Check a section of exactly this assistant and return its revision.
pub(crate) fn check_whole_memory(
    record: &PersonalUiaRecord,
    bytes: &[u8],
    key: &RecoveryKey,
) -> Result<u64, HostError> {
    Ok(import_section(&Namespace::hosted(record)?, bytes, key)?.revision)
}

/// Write a section into an empty staged instance directory. It gets a key of
/// its own and a revision above the live store. Facts that are known as
/// forgotten stay forgotten.
pub(crate) fn restore_whole_memory(
    staged: &File,
    live: Option<&File>,
    record: &PersonalUiaRecord,
    bytes: &[u8],
    key: &RecoveryKey,
    known: &BTreeMap<ContentDigest, NonZeroU64>,
    now: Timestamp,
) -> Result<(), HostError> {
    let namespace = Namespace::hosted(record)?;
    let section = import_section(&namespace, bytes, key)?;
    let replaced = match live {
        Some(live) => hosted_state(live, &namespace)?.map_or(0, |state| state.revision),
        None => 0,
    };
    let purpose = namespace.purpose();
    let (mut state, _) = store::reseal(&section.state, &mut |sealed| {
        custody::import(staged, &purpose, &sealed, key)
    })?;
    for (space, row) in &mut state.spaces {
        for (fact, record) in &mut row.records {
            if let Some(revision) = known.get(&commitment(&namespace, space, fact)?)
                && *revision >= record.revision
            {
                record.value = None;
                record.author = None;
                record.revision = *revision;
                record.updated = now;
            }
        }
    }
    state.revision = section
        .revision
        .max(replaced)
        .checked_add(1)
        .ok_or_else(unavailable)?;
    state.retired = state.revision;
    state.previous = None;
    state.follows = Some(0);
    store::Store::open(staged, &namespace, true)?.install_restored(
        &state,
        Timestamp::MAX,
        || Ok(()),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsStr,
        fs,
        os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _},
    };

    use clap::Parser as _;

    use super::{
        super::{
            model::{InstancePurpose, InstanceRight},
            shared::{self, Access, tests::Rig},
            tests::{Fixture, selector, write},
        },
        *,
    };
    use crate::cli::{Cli, Command as Root, UiaAction};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const TEXT: &str = "The heating is off in May.";

    /// A place for keys and one for backups, both outside every home.
    struct Vault(tempfile::TempDir);

    impl Vault {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            for name in ["keys", "backups"] {
                let path = root.path().join(name);
                fs::create_dir(&path)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(Self(root))
        }

        fn key(&self, name: &str) -> PathBuf {
            self.0.path().join("keys").join(name)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.path().join("backups").join(name)
        }

        fn put(&self, name: &str, value: &Value) -> TestResult {
            private(&self.file(name), &serde_json::to_vec(value)?)
        }

        fn new_key(&self, name: &str) -> Action {
            Action::Backup(Command::CreateRecoveryKey {
                key_file: self.key(name),
            })
        }

        fn create(&self, name: &str, shared_store: bool) -> Action {
            Action::Backup(Command::Create {
                file: self.file(name),
                key_file: self.key("key"),
                include_turns: false,
                include_private: false,
                shared_store,
            })
        }

        fn restore(&self, name: &str, key: &str, shared_store: bool) -> Action {
            Action::Backup(Command::Restore {
                file: self.file(name),
                key_file: self.key(key),
                shared_store,
            })
        }

        /// A key and one backup of the fixture.
        fn backed_up(f: &Fixture) -> TestResult<Self> {
            let vault = Self::new()?;
            f.change("recovery-key", vault.new_key("key"), None)?;
            f.change("backup", vault.create("first", false), None)?;
            Ok(vault)
        }
    }

    fn private(path: &Path, bytes: &[u8]) -> TestResult {
        fs::write(path, bytes)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    fn rotate() -> Action {
        Action::Custody(CustodyCommand::Rotate {
            shared_store: false,
        })
    }

    fn args(mode: Mode, id: &str, action: Action, confirm: Option<&Value>) -> SpaceArgs {
        SpaceArgs {
            mode,
            mutation_id: Some(id.into()),
            confirm: confirm.and_then(Value::as_str).map(str::to_owned),
            action,
        }
    }

    /// One written and readable fact in `a`.
    fn filled(mode: Mode) -> TestResult<Fixture> {
        let f = Fixture::new(mode)?;
        f.create("a")?;
        f.select(&["a"], "a", 0)?;
        f.allow("write-a", Right::Write, "a")?;
        f.change("save-a", write("a", 0, None), Some(TEXT))?;
        f.allow("read-a", Right::Read, "a")?;
        Ok(f)
    }

    fn text(f: &Fixture, space: &str) -> TestResult<Value> {
        Ok(f.prepare(Action::Read(selector(space)), None)?["text"].take())
    }

    fn data(f: &Fixture) -> TestResult<PathBuf> {
        let name = store::Store::directory_name(&f.namespace()?);
        Ok(f.context(false).home.join(name).join("state.v1"))
    }

    fn floor(f: &Fixture) -> TestResult<PathBuf> {
        let name = format!(".memory-floor-{}", f.namespace()?.id);
        Ok(f.context(false).home.join(name))
    }

    fn keys(f: &Fixture) -> TestResult<PathBuf> {
        let name = format!(".uia-key-{}", f.namespace()?.purpose());
        Ok(f.context(false).home.join(name))
    }

    fn empty(f: &Fixture) -> TestResult {
        fs::remove_dir_all(data(f)?.parent().ok_or("store")?)?;
        fs::remove_dir_all(keys(f)?)?;
        fs::remove_file(floor(f)?)?;
        assert_eq!(fs::read_dir(f.context(false).home)?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_new_key_changes_neither_texts_nor_revisions_nor_rights() -> TestResult {
        for mode in [Mode::Hosted, Mode::Local, Mode::Private] {
            let f = filled(mode)?;
            let preview = f.prepare(rotate(), None)?;
            assert_eq!(preview["details"]["next_generation"], 1);
            assert_eq!(preview["details"]["sealed_values"], 1);
            assert!(!keys(&f)?.join("kek.1").exists());
            let grants = f.state()?.grants.len();
            let done = f.change("rotate", rotate(), None)?;
            assert_eq!(done["details"]["previous_key_removed"], true);
            assert!(!keys(&f)?.join("kek").exists() && keys(&f)?.join("kek.1").exists());

            let state = f.state()?;
            assert_eq!(state.grants.len(), grants);
            let row = &state.spaces["a"].records["label"];
            assert_eq!(row.revision.get(), 1);
            let value = row.value.as_ref().ok_or("value")?;
            assert_eq!(value.sealed.key_generation, Some(1));
            assert_eq!(text(&f, "a")?, TEXT);
            f.change(
                "save-again",
                write("a", 1, None),
                Some("The heating is on."),
            )?;
            let status = Action::Custody(CustodyCommand::Status {
                shared_store: false,
            });
            let status = f.prepare(status, None)?;
            assert_eq!(status["key_generation"], 1);
            assert_eq!(status["unfinished"], false);
            assert!(!status.to_string().contains("heating"));
        }
        Ok(())
    }

    #[test]
    fn an_interrupted_key_change_is_finished_by_the_same_confirmation() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let mut review = args(Mode::Hosted, "rotate", rotate(), None);
        let preview = f.call(&review, None)?;
        let old = (fs::read(keys(&f)?.join("kek"))?, fs::read(floor(&f)?)?);
        // Stopped after the new key, before anything was sealed under it.
        custody::advance(f.context(false).instance, &f.namespace()?.purpose())?;
        assert_eq!(text(&f, "a")?, TEXT);
        review.confirm = preview["confirmation"].as_str().map(str::to_owned);
        let done = f.call(&review, None)?;
        assert_eq!(done["details"]["previous_key_removed"], true);

        // Stopped after the new snapshot, before its mark and the clean-up.
        private(&keys(&f)?.join("kek"), &old.0)?;
        fs::write(floor(&f)?, &old.1)?;
        assert_eq!(text(&f, "a")?, TEXT);
        let again = f.call(&review, None)?;
        assert_eq!(again["state"], "replayed");
        assert_eq!(again["previous_key_removed"], true);
        assert!(!keys(&f)?.join("kek").exists());
        assert_eq!(text(&f, "a")?, TEXT);

        // A foreign store could still need the key of a hosted one.
        fs::create_dir(f.context(false).home.join("memory-spaces-foreign"))?;
        assert!(f.prepare(rotate(), None).is_err());
        Ok(())
    }

    #[test]
    fn a_backup_returns_into_the_same_and_into_an_emptied_store() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let vault = Vault::new()?;
        f.prepare(vault.new_key("key"), None)?;
        assert!(!vault.key("key").exists());
        f.change("recovery-key", vault.new_key("key"), None)?;
        f.prepare(vault.create("first", false), None)?;
        assert!(!vault.file("first").exists());
        let before = fs::read(data(&f)?)?;
        let made = f.change("backup", vault.create("first", false), None)?;
        assert_eq!(made["details"]["shared_store_included"], false);
        assert_eq!(made["details"]["counts"]["records"], 1);
        assert_eq!(fs::read(data(&f)?)?, before);

        let bytes = fs::read(vault.file("first"))?;
        let recovery = fs::read(vault.key("key"))?;
        let local = fs::read(keys(&f)?.join("kek"))?;
        let recovery = &recovery[recovery.len() - local.len()..];
        for secret in [TEXT.as_bytes(), recovery, local.as_slice()] {
            assert!(!bytes.windows(secret.len()).any(|part| part == secret));
            let numbers = serde_json::to_string(secret)?;
            let numbers = numbers.trim_matches(['[', ']']);
            assert!(!String::from_utf8_lossy(&bytes).contains(numbers));
        }
        let verify = Action::Backup(Command::Verify {
            file: vault.file("first"),
            key_file: vault.key("key"),
            shared_store: false,
        });
        assert_eq!(f.prepare(verify, None)?["state"], "verified");

        f.change("restore", vault.restore("first", "key", false), None)?;
        assert!(text(&f, "a").is_err());
        f.allow("read-same", Right::Read, "a")?;
        assert_eq!(text(&f, "a")?, TEXT);

        empty(&f)?;
        let preview = f.prepare(vault.restore("first", "key", false), None)?;
        assert_eq!(preview["details"]["restored"], 1);
        assert_eq!(fs::read_dir(f.context(false).home)?.count(), 0);
        let done = f.change("restore", vault.restore("first", "key", false), None)?;
        let old = made["backup_revision"].as_u64().ok_or("revision")?;
        assert_eq!(done["revision"], old + 1);
        // Stopped before the first mark was written.
        fs::remove_file(floor(&f)?)?;
        f.allow("read-new", Right::Read, "a")?;
        assert_eq!(text(&f, "a")?, TEXT);
        Ok(())
    }

    #[test]
    fn a_restore_ends_every_right_and_keeps_newer_deletions_and_facts() -> TestResult {
        let f = filled(Mode::Hosted)?;
        f.create("b")?;
        f.allow("write-b", Right::Write, "b")?;
        f.select(&["a", "b"], "b", 1)?;
        f.change("save-b", write("b", 0, None), Some("The door is red."))?;
        let share = clients::Command::Share {
            spaces: vec!["a".into()],
            project_records: vec![],
            expires_at: None,
            view: false,
            save: false,
            forget: false,
            select: false,
            revoke: false,
            manage_shared: false,
            grant: false,
        };
        f.change("share-a", Action::Clients(share), None)?;
        let pin = profile::Command::Pin {
            preset: profile::Preset::CloudPersonal,
            expected_revision: 0,
            thread: None,
            read: vec!["a".into()],
            write: None,
            no_memory: false,
            automatic_recall: true,
        };
        f.change("pin", Action::Profile(pin), None)?;
        let vault = Vault::backed_up(&f)?;

        let forget = Action::Forget {
            selector: selector("b"),
            expected_revision: 1,
        };
        f.change("forget-b", forget, None)?;
        f.select(&["a", "b"], "a", 2)?;
        f.change("change-a", write("a", 1, None), Some("The heating is on."))?;
        f.create("c")?;
        f.allow("write-c", Right::Write, "c")?;
        f.select(&["a", "b", "c"], "c", 3)?;
        f.change("save-c", write("c", 0, None), Some("The roof is new."))?;
        let mark = fs::read(floor(&f)?)?;
        let old = fs::read(data(&f)?)?;

        let done = f.change("restore", vault.restore("first", "key", false), None)?;
        let details = &done["details"];
        assert_eq!(details["replaces_newer_store"], true);
        for (name, count) in [("replaced", 1), ("kept_forgotten", 1), ("kept_newer", 1)] {
            assert_eq!(details[name], count, "{name}");
        }
        let state = f.state()?;
        assert!(state.grants.is_empty() && state.clients.is_empty());
        assert!(state.follows.is_none());
        assert_eq!(state.receipts.len(), 1);
        let row = |space: &str| &state.spaces[space].records["label"];
        assert_eq!(row("a").revision.get(), 3);
        assert!(row("b").value.is_none());
        assert_eq!((row("b").revision.get(), row("c").revision.get()), (2, 1));
        let show = profile::Command::Show { thread: None };
        let shown = f.prepare(Action::Profile(show), None)?;
        assert_eq!(shown["pinned"], true);
        assert_eq!(shown["automatic_recall"], false);
        assert_eq!(shown["read"], json!(["a"]));

        // Stopped between the new snapshot and its mark.
        fs::write(floor(&f)?, mark)?;
        assert!(f.state().is_ok());
        f.allow("read-again", Right::Read, "a")?;
        assert_eq!(text(&f, "a")?, TEXT);
        fs::write(data(&f)?, old)?;
        assert!(f.state().is_err());
        assert!(
            f.prepare(vault.restore("first", "key", false), None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_derived_fact_never_returns_and_later_text_stays() -> TestResult {
        for rewritten in [false, true] {
            let f = filled(Mode::Hosted)?;
            f.create("c")?;
            f.allow("write-c", Right::Write, "c")?;
            f.allow("derive-a", Right::Derive, "a")?;
            f.select(&["a"], "c", 1)?;
            f.change(
                "save-c",
                write("c", 0, Some("a:label")),
                Some("Nobody heats in May."),
            )?;
            let vault = Vault::new()?;
            f.change("recovery-key", vault.new_key("key"), None)?;
            let made = f.change("backup", vault.create("first", false), None)?;
            assert_eq!(made["details"]["counts"]["derived_left_out"], 1);
            if rewritten {
                f.change("own-c", write("c", 1, None), Some("The roof is new."))?;
            }
            let done = f.change("restore", vault.restore("first", "key", false), None)?;
            let gone = usize::from(!rewritten);
            assert_eq!(done["details"]["retired_derived"], gone);
            let state = f.state()?;
            let row = &state.spaces["c"].records["label"];
            assert_eq!(row.revision.get(), 2);
            assert_eq!(row.value.is_some(), rewritten);
        }
        Ok(())
    }

    #[test]
    fn an_unfit_backup_is_refused_and_leaves_the_store_untouched() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let vault = Vault::backed_up(&f)?;
        let mut review = args(
            Mode::Hosted,
            "restore",
            vault.restore("first", "key", false),
            None,
        );
        let preview = f.call(&review, None)?;
        f.create("b")?;
        let before = fs::read(data(&f)?)?;
        review.confirm = preview["confirmation"].as_str().map(str::to_owned);
        assert!(f.call(&review, None).is_err());

        f.change("second-key", vault.new_key("second"), None)?;
        let good: Value = serde_json::from_slice(&fs::read(vault.file("first"))?)?;
        let changed = |edit: fn(&mut Value)| {
            let mut value = good.clone();
            edit(&mut value);
            value
        };
        let first = |value: &mut Value| {
            let byte = &mut value["sealed"]["ciphertext"][0];
            *byte = json!(byte.as_u64().unwrap_or_default() ^ 1);
        };
        vault.put("byte", &changed(first))?;
        vault.put("revision", &changed(|v| v["header"]["revision"] = json!(1)))?;
        vault.put("field", &changed(|v| v["header"]["later"] = json!(1)))?;
        vault.put(
            "format",
            &changed(|v| v["header"]["format"] = json!("harw.memory-backup/v2")),
        )?;
        private(&vault.file("cut"), b"{\"header\":")?;
        for (name, key, expected) in [
            ("first", "second", DAMAGED),
            ("byte", "key", DAMAGED),
            ("revision", "key", DAMAGED),
            ("cut", "key", DAMAGED),
            ("field", "key", OTHER_VERSION),
            ("format", "key", OTHER_VERSION),
            ("absent", "key", MISSING),
        ] {
            let result = f.prepare(vault.restore(name, key, false), None);
            assert!(
                matches!(&result, Err(HostError::Denied(text)) if text == expected),
                "{name}"
            );
        }
        assert_eq!(fs::read(data(&f)?)?, before);

        let other = Fixture::new(Mode::Local)?;
        assert!(matches!(
            other.prepare(vault.restore("first", "key", false), None),
            Err(HostError::Denied(text)) if text == OTHER_STORE
        ));
        assert_eq!(fs::read_dir(other.context(false).home)?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_later_field_of_the_payload_is_refused() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let vault = Vault::backed_up(&f)?;
        let keys = place(&vault.key("key"))?;
        let key = RecoveryKey::load(&keys.directory, keys.name())?;
        let bytes = fs::read(vault.file("first"))?;
        let Document { mut header, sealed } = serde_json::from_slice(&bytes)?;
        let payload = key.open(PURPOSE, header.scope()?.as_bytes(), &sealed)?;
        let mut state: Value = serde_json::from_slice(&payload)?;
        state["later"] = json!({"a": 1});
        let payload = serde_json::to_vec(&state)?;
        header.state = ContentDigest::of(&payload);
        let sealed = key.seal(PURPOSE, header.scope()?.as_bytes(), &payload)?;
        let bytes = serde_json::to_vec(&Document { header, sealed })?;
        assert!(matches!(
            import_section(&f.namespace()?, &bytes, &key),
            Err(HostError::Denied(text)) if text == OTHER_VERSION
        ));
        Ok(())
    }

    #[test]
    fn unlisted_fields_are_completed_and_never_replaced() -> TestResult {
        let saved = || {
            json!({
                "grants": {"x": 1}, "later": {"a": 2, "b": 3}, "newer": {"c": 1}, "limit": 7,
            })
        };
        let mut current = json!({"grants": {}, "later": {"a": 1}, "limit": 5});
        complete(&mut current, saved(), false)?;
        assert_eq!(
            current,
            json!({"grants": {}, "later": {"a": 1, "b": 3}, "newer": {"c": 1}, "limit": 5})
        );
        let mut fresh = json!({"grants": {}, "later": {}, "limit": 0});
        complete(&mut fresh, saved(), true)?;
        assert_eq!(fresh["limit"], 7);
        assert_eq!(fresh["grants"], json!({}));
        Ok(())
    }

    #[test]
    fn turns_and_the_private_store_need_their_own_choice() -> TestResult {
        let f = filled(Mode::Private)?;
        let vault = Vault::new()?;
        f.change("recovery-key", vault.new_key("key"), None)?;
        assert!(matches!(
            f.prepare(vault.create("first", false), None),
            Err(HostError::Denied(text)) if text == PRIVATE
        ));
        let mut action = vault.create("first", false);
        if let Action::Backup(Command::Create {
            include_private, ..
        }) = &mut action
        {
            *include_private = true;
        }
        f.change("backup", action, None)?;

        let context = f.context(false);
        let keys = place(&vault.key("key"))?;
        let key = RecoveryKey::load(&keys.directory, keys.name())?;
        let namespace = f.namespace()?;
        for keep in [true, false] {
            let mut state = f.state()?;
            let turn = inference::fixture_turn("home", context.now)?;
            state.turns.insert("first".into(), turn);
            let (bytes, counts) =
                export_section(context.instance, &namespace, state, keep, &key, context.now)?;
            assert_eq!(counts.turns, usize::from(keep));
            assert_eq!(counts.turns_left_out, Some(usize::from(!keep)));
            let section = import_section(&namespace, &bytes, &key)?;
            assert_eq!(section.state.turns.len(), usize::from(keep));
        }
        Ok(())
    }

    #[test]
    fn files_are_never_replaced_and_the_key_stays_apart() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let vault = Vault::backed_up(&f)?;
        let before = (fs::read(vault.key("key"))?, fs::read(vault.file("first"))?);
        assert!(f.prepare(vault.new_key("key"), None).is_err());
        assert!(f.prepare(vault.create("first", false), None).is_err());
        assert_eq!(fs::read(vault.key("key"))?, before.0);
        assert_eq!(fs::read(vault.file("first"))?, before.1);
        for key_file in [
            f.context(false).home.join("key"),
            PathBuf::from("relative-key"),
            vault.file("../keys/other"),
        ] {
            let action = Action::Backup(Command::CreateRecoveryKey { key_file });
            assert!(f.prepare(action, None).is_err());
        }
        // The report could not name a folder that is no text.
        let folder = vault.0.path().join(OsStr::from_bytes(b"no-text-\xff"));
        fs::create_dir(&folder)?;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
        assert!(place(&folder.join("first")).is_err());
        // Neither beside its key nor with a seed of the local custodian.
        for (file, key_file) in [
            (vault.key("beside"), vault.key("key")),
            (vault.file("second"), keys(&f)?.join("kek")),
        ] {
            let action = Action::Backup(Command::Create {
                file,
                key_file,
                include_turns: false,
                include_private: false,
                shared_store: false,
            });
            assert!(f.prepare(action, None).is_err());
        }
        let nothing = Fixture::new(Mode::Hosted)?;
        assert!(matches!(
            nothing.prepare(vault.create("empty", false), None),
            Err(HostError::Denied(text)) if text == EMPTY
        ));
        assert_eq!(fs::read_dir(nothing.context(false).home)?.count(), 0);
        Ok(())
    }

    #[test]
    fn the_shared_store_is_covered_and_returns_without_any_right() -> TestResult {
        let rig = Rig::new(filled(Mode::Hosted)?)?;
        let space = String::from("family");
        let create = shared::Command::Create {
            space: space.clone(),
        };
        rig.change(&rig.first, "create", create, None)?;
        let grant = shared::Command::Grant {
            access: Access {
                space: space.clone(),
                assistant: rig.first.instance.instance_id.clone(),
                right: InstanceRight::Write,
                purpose: InstancePurpose::Conversation,
            },
            expires_at: None,
        };
        rig.change(&rig.first, "grant", grant, None)?;
        let save = shared::Command::Write {
            selector: Selector {
                space,
                fact: "heating".into(),
            },
            expected_revision: 0,
        };
        rig.change(&rig.first, "save", save, Some(TEXT))?;

        let namespace = rig.namespace()?;
        let apply = |id: &str, action: &dyn Fn() -> Action| -> TestResult<Value> {
            let call = |confirm: Option<&Value>| {
                execute(
                    &rig.context(&rig.first),
                    &namespace,
                    &args(Mode::Hosted, id, action(), confirm),
                    None,
                    digest(&rig.first)?,
                    || Ok(()),
                )
            };
            let preview = call(None)?;
            Ok(call(Some(&preview["confirmation"]))?)
        };
        let vault = Vault::new()?;
        apply("recovery-key", &|| vault.new_key("key"))?;
        let made = apply("backup", &|| vault.create("family", true))?;
        assert_eq!(made["details"]["shared_store_included"], true);
        assert_eq!(made["details"]["own_store_included"], false);
        let turned = apply("rotate", &|| {
            Action::Custody(CustodyCommand::Rotate { shared_store: true })
        })?;
        assert_eq!(turned["details"]["previous_key_removed"], true);
        assert_eq!(rig.state()?.instance_grants.len(), 1);

        assert!(vault.restore("family", "key", true).on_shared_store());
        apply("restore", &|| vault.restore("family", "key", true))?;
        let state = rig.state()?;
        assert!(state.instance_grants.is_empty());
        let row = &state.spaces["family"].records["heating"];
        assert!(row.value.is_some() && row.author.is_some());
        // The backup of one store never fits another one.
        assert!(
            rig.f
                .prepare(vault.restore("family", "key", false), None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn every_command_parses_and_only_reading_ones_are_read_only() -> TestResult {
        let base = ["harw", "uia", "memory", "--device", "device-a", "spaces"];
        let files = ["--file", "/a/backup", "--key-file", "/b/key"];
        let status: &[&str] = &["custody", "status"];
        let rotate: &[&str] = &["custody", "rotate", "--shared-store"];
        let key: &[&str] = &["backup", "create-recovery-key", "--key-file", "/b/key"];
        let create = [
            ["backup", "create", "--include-turns", "--include-private"].as_slice(),
            files.as_slice(),
        ]
        .concat();
        let verify = [["backup", "verify"].as_slice(), files.as_slice()].concat();
        let restore = [
            ["backup", "restore", "--shared-store"].as_slice(),
            files.as_slice(),
        ]
        .concat();
        for (tail, readonly, paused, shared) in [
            (status, true, true, false),
            (rotate, false, false, true),
            (key, false, true, false),
            (create.as_slice(), false, true, false),
            (verify.as_slice(), true, true, false),
            (restore.as_slice(), false, false, true),
        ] {
            let cli = Cli::try_parse_from([base.as_slice(), tail].concat())?;
            let Some(Root::Uia {
                action: UiaAction::Memory(memory),
            }) = cli.command
            else {
                return Err("wrong command".into());
            };
            let super::super::super::MemoryAction::Spaces(spaces) = memory.action else {
                return Err("wrong memory action".into());
            };
            let action = &spaces.action;
            assert_eq!(action.readonly(), readonly);
            assert_eq!(action.permitted_while_paused(), paused);
            assert_eq!(action.on_shared_store(), shared);
            assert!(!action.uses_device_grant() && !action.discloses());
        }
        let missing = [
            base.as_slice(),
            &["backup", "verify", "--file", "/a/backup"],
        ]
        .concat();
        assert!(Cli::try_parse_from(missing).is_err());
        Ok(())
    }
}
