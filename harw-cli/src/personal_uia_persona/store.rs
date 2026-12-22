//! One coordinator-local Persona history for the installed definition.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, write_atomic_at_with_outcome,
};
use harw_runtime::personal_persona::PersonalPersonaOverrides;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::learning::State;
use crate::personal_uia_provision::open_private;

const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEAD_BYTES: usize = 1024;
const LOCK: &str = ".personal-persona.lock";
const VERSION: u8 = 1;

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) revision: u64,
    pub(crate) fields: PersonalPersonaOverrides,
}

/// The exact reviewed transition stays with each immutable history entry.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    restored_revision: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    scope: ContentDigest,
    entries: Vec<Revision>,
    #[serde(default, skip_serializing_if = "State::is_empty")]
    learning: State,
}

impl Ledger {
    fn empty(scope: ContentDigest) -> Self {
        Self {
            version: VERSION,
            scope,
            entries: Vec::new(),
            learning: State::default(),
        }
    }

    fn revision(&self) -> u64 {
        self.entries.len() as u64
    }

    fn current(&self) -> Snapshot {
        self.entries
            .last()
            .map_or_else(Snapshot::default, |entry| Snapshot {
                revision: self.revision(),
                fields: entry
                    .fields
                    .clone()
                    .with_preferences(self.learning.at(self.revision())),
            })
    }

    fn valid_restore(&self, before: u64, source: u64, fields: &PersonalPersonaOverrides) -> bool {
        source < before && self.fields_at(source).as_ref() == Some(fields)
    }

    fn fields_at(&self, revision: u64) -> Option<PersonalPersonaOverrides> {
        match revision {
            0 => Some(PersonalPersonaOverrides::default()),
            previous => self
                .entries
                .get(usize::try_from(previous - 1).ok()?)
                .map(|entry| {
                    entry
                        .fields
                        .clone()
                        .with_preferences(self.learning.at(previous))
                }),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Journal {
    Legacy,
    A,
    B,
}

impl Journal {
    fn name(self, scope: ContentDigest) -> String {
        match self {
            Self::Legacy => format!("persona-{scope}.json"),
            Self::A => format!("persona-{scope}.a.json"),
            Self::B => format!("persona-{scope}.b.json"),
        }
    }

    fn alternate(current: Option<Self>) -> Self {
        if current == Some(Self::A) {
            Self::B
        } else {
            Self::A
        }
    }
}

/// The separate head is the sole commit point. An unreferenced journal
/// image is an interrupted draft or a previous committed image.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    version: u8,
    scope: ContentDigest,
    revision: u64,
    journal: Option<Journal>,
    digest: ContentDigest,
}

impl Head {
    fn new(ledger: &Ledger, journal: Option<Journal>, bytes: &[u8]) -> Self {
        Self {
            version: VERSION,
            scope: ledger.scope,
            revision: ledger.revision(),
            journal,
            digest: ContentDigest::of(bytes),
        }
    }
}

pub(super) fn current(instance: &File, record: &PersonalUiaRecord) -> Result<Snapshot, HostError> {
    Ok(read(instance, scope(record)?)?.current())
}

pub(super) fn load_learning(
    instance: &File,
    record: &PersonalUiaRecord,
) -> Result<(Snapshot, State), HostError> {
    let ledger = read(instance, scope(record)?)?;
    Ok((ledger.current(), ledger.learning))
}

/// Capability inspection must never anchor, migrate or create a journal.
/// Legacy and partially published data require an explicit Persona read.
pub(super) fn peek_learning(
    instance: &File,
    record: &PersonalUiaRecord,
) -> Result<(Snapshot, State), HostError> {
    let scope = scope(record)?;
    let head = read_head(instance, scope)?;
    let ledger = match &head {
        Some(head) if head.journal != Some(Journal::Legacy) => read_committed(instance, head)?,
        Some(_) => return Err(unavailable()),
        None => {
            require_no_alternates(instance, scope)?;
            if entry_type_at(instance.as_fd(), Path::new(&Journal::Legacy.name(scope)))?.is_some() {
                return Err(unavailable());
            }
            Ledger::empty(scope)
        }
    };
    if read_head(instance, scope)? != head {
        return Err(conflict());
    }
    Ok((ledger.current(), ledger.learning))
}

/// Keep the reviewed Persona record stable through one bounded local check
/// or publication. The action never performs inference or transport I/O.
pub(super) fn with_current_snapshot<T>(
    instance: &File,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    action: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    let scope = scope(record)?;
    let _lock = persona_lock(instance, false)?;
    let ledger = match read_head(instance, scope)? {
        Some(head) if head.journal != Some(Journal::Legacy) => read_committed(instance, &head)?,
        Some(_) => return Err(conflict()),
        None => {
            require_no_alternates(instance, scope)?;
            if entry_type_at(instance.as_fd(), Path::new(&Journal::Legacy.name(scope)))?.is_some() {
                return Err(conflict());
            }
            Ledger::empty(scope)
        }
    };
    if ledger.current() != *expected {
        return Err(HostError::Revoked);
    }
    action()
}

pub(super) fn fields_at(
    instance: &File,
    record: &PersonalUiaRecord,
    revision: u64,
) -> Result<PersonalPersonaOverrides, HostError> {
    read(instance, scope(record)?)?
        .fields_at(revision)
        .ok_or(HostError::NotFound)
}

/// Persist the complete candidate to the inactive slot before advancing
/// the private head. The existing journal remains intact until publication.
pub(super) fn append(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    restored_revision: Option<u64>,
) -> Result<Snapshot, HostError> {
    publish(instance, instance_path, record, |ledger| {
        if ledger.current() != *expected
            || (restored_revision.is_none() && fields == expected.fields)
        {
            return Err(conflict());
        }
        if restored_revision
            .is_some_and(|source| !ledger.valid_restore(expected.revision, source, &fields))
        {
            return Err(conflict());
        }
        ledger.learning.owner_edit(&expected.fields, &fields);
        let revision = ledger.revision() + 1;
        ledger
            .learning
            .record_version(revision, fields.preferences())?;
        ledger.entries.push(Revision {
            fields,
            receipt,
            restored_revision,
        });
        Ok(())
    })
}

/// The observation cursor, receipt, policy budget and optional new field
/// revision share one private head. A cursor-only check leaves the public
/// Persona revision and all exact disclosure grants undisturbed.
pub(super) fn commit_learning(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    state: State,
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
) -> Result<Snapshot, HostError> {
    commit_learning_guarded(
        instance,
        instance_path,
        record,
        expected,
        state,
        fields,
        receipt,
        &|| true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_learning_guarded(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    mut state: State,
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    live: &dyn Fn() -> bool,
) -> Result<Snapshot, HostError> {
    publish_checked(instance, instance_path, record, live, |ledger| {
        if ledger.current() != *expected
            || ledger.learning.generation != state.generation
            || expected.fields.owner() != fields.owner()
        {
            return Err(conflict());
        }
        state.generation = state.generation.checked_add(1).ok_or_else(conflict)?;
        if fields != expected.fields {
            state.record_version(ledger.revision() + 1, fields.preferences())?;
            ledger.entries.push(Revision {
                fields,
                receipt,
                restored_revision: None,
            });
        }
        ledger.learning = state;
        Ok(())
    })
}

fn publish(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    change: impl FnOnce(&mut Ledger) -> Result<(), HostError>,
) -> Result<Snapshot, HostError> {
    publish_checked(instance, instance_path, record, &|| true, change)
}

fn publish_checked(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    live: &dyn Fn() -> bool,
    change: impl FnOnce(&mut Ledger) -> Result<(), HostError>,
) -> Result<Snapshot, HostError> {
    let _lock = write_lock(instance)?;
    let reopened = open_private(instance_path)?;
    if (instance.metadata()?.dev(), instance.metadata()?.ino())
        != (reopened.metadata()?.dev(), reopened.metadata()?.ino())
    {
        return Err(HostError::Revoked);
    }
    let scope = scope(record)?;
    let (head, mut ledger) = under_write_lock(instance, scope)?;
    change(&mut ledger)?;
    ledger.learning.validate(ledger.revision())?;
    let bytes = encode_ledger(&ledger)?;
    let next = Journal::alternate(head.journal);
    write_private(instance, &next.name(scope), &bytes)?;
    let head = Head::new(&ledger, Some(next), &bytes);
    let sealed = serde_json::to_vec(&head).map_err(|_| unavailable())?;
    match harw_fsutil::write_atomic_at_checked(
        instance.as_fd(),
        OsStr::new(&head_name(head.scope)),
        &sealed,
        AtomicWriteOptions::private(),
        || {
            live()
                .then_some(())
                .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))
        },
    )? {
        AtomicWriteOutcome::Committed => {}
        AtomicWriteOutcome::DurabilityUncertain(_) => return Err(unavailable()),
    }

    Ok(ledger.current())
}

fn scope(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.persona-history/v1",
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.canonical_session,
        &record.definition,
    ))
    .map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&bytes))
}

fn read(instance: &File, scope: ContentDigest) -> Result<Ledger, HostError> {
    if let Some(head) = read_head(instance, scope)? {
        if head.journal == Some(Journal::Legacy) {
            let _lock = write_lock(instance)?;
            return under_write_lock(instance, scope).map(|(_, ledger)| ledger);
        }
        let ledger = read_committed(instance, &head)?;
        if read_head(instance, scope)?.as_ref() != Some(&head) {
            return Err(conflict());
        }
        return Ok(ledger);
    }
    require_no_alternates(instance, scope)?;
    if read_private(instance, &Journal::Legacy.name(scope), MAX_HISTORY_BYTES)?.is_some() {
        let _lock = write_lock(instance)?;
        let (_, ledger) = under_write_lock(instance, scope)?;
        return Ok(ledger);
    }
    // A truly untouched instance can inherit the installed definition. Never
    // synthesize revision zero when an anchor or draft has appeared meanwhile.
    if read_head(instance, scope)?.is_some() {
        return Err(conflict());
    }
    require_no_alternates(instance, scope)?;
    Ok(Ledger::empty(scope))
}

fn under_write_lock(instance: &File, scope: ContentDigest) -> Result<(Head, Ledger), HostError> {
    let head = match read_head(instance, scope)? {
        Some(head) => head,
        None => {
            require_no_alternates(instance, scope)?;
            let baseline =
                match read_private(instance, &Journal::Legacy.name(scope), MAX_HISTORY_BYTES)? {
                    Some(bytes) => Head::new(
                        &decode_ledger(scope, &bytes)?,
                        Some(Journal::Legacy),
                        &bytes,
                    ),
                    None => {
                        let ledger = Ledger::empty(scope);
                        Head::new(&ledger, None, &encode_ledger(&ledger)?)
                    }
                };
            // Publish the exact legacy or pristine baseline before writing any
            // alternate. The next reader can recover after a crash here.
            write_head(instance, &baseline)?;
            baseline
        }
    };
    let ledger = read_committed(instance, &head)?;
    if head.journal != Some(Journal::Legacy) {
        return Ok((head, ledger));
    }

    // Adopt the legacy data without incrementing its revision. After this
    // promotion an absent head cannot reintroduce the old single-file state.
    let bytes = read_private(instance, &Journal::Legacy.name(scope), MAX_HISTORY_BYTES)?
        .ok_or_else(unavailable)?;
    if ContentDigest::of(&bytes) != head.digest {
        return Err(unavailable());
    }
    write_private(instance, &Journal::A.name(scope), &bytes)?;
    let promoted = Head::new(&ledger, Some(Journal::A), &bytes);
    write_head(instance, &promoted)?;
    Ok((promoted, ledger))
}

fn read_committed(instance: &File, head: &Head) -> Result<Ledger, HostError> {
    let Some(journal) = head.journal else {
        let empty = Ledger::empty(head.scope);
        if &Head::new(&empty, None, &encode_ledger(&empty)?) != head {
            return Err(unavailable());
        }
        return Ok(empty);
    };
    let bytes = read_private(instance, &journal.name(head.scope), MAX_HISTORY_BYTES)?
        .ok_or_else(unavailable)?;
    if ContentDigest::of(&bytes) != head.digest {
        return Err(unavailable());
    }
    let ledger = decode_ledger(head.scope, &bytes)?;
    if ledger.revision() != head.revision {
        return Err(unavailable());
    }
    Ok(ledger)
}

fn decode_ledger(scope: ContentDigest, bytes: &[u8]) -> Result<Ledger, HostError> {
    let ledger: Ledger = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
    if ledger.version != VERSION || ledger.scope != scope {
        return Err(unavailable());
    }
    ledger.learning.validate(ledger.revision())?;
    // Before anchoring legacy bytes, enforce the same source and content
    // checks as append. Each index is the revision just before that entry.
    for (before, entry) in ledger.entries.iter().enumerate() {
        if entry.restored_revision.is_some_and(|source| {
            let restored = entry
                .fields
                .clone()
                .with_preferences(ledger.learning.at(before as u64 + 1));
            !ledger.valid_restore(before as u64, source, &restored)
        }) {
            return Err(unavailable());
        }
    }
    Ok(ledger)
}

fn encode_ledger(ledger: &Ledger) -> Result<Vec<u8>, HostError> {
    let bytes = serde_json::to_vec(ledger).map_err(|_| unavailable())?;
    if bytes.len() > MAX_HISTORY_BYTES {
        return Err(HostError::Storage(
            "Die Personal-UIA-Persona-Historie ist voll.".into(),
        ));
    }
    Ok(bytes)
}

fn head_name(scope: ContentDigest) -> String {
    format!("persona-{scope}.head.json")
}

fn read_head(instance: &File, scope: ContentDigest) -> Result<Option<Head>, HostError> {
    let Some(bytes) = read_private(instance, &head_name(scope), MAX_HEAD_BYTES)? else {
        return Ok(None);
    };
    let head: Head = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    if head.version != VERSION || head.scope != scope {
        return Err(unavailable());
    }
    Ok(Some(head))
}

fn write_head(instance: &File, head: &Head) -> Result<(), HostError> {
    let bytes = serde_json::to_vec(head).map_err(|_| unavailable())?;
    write_private(instance, &head_name(head.scope), &bytes)
}

fn require_no_alternates(instance: &File, scope: ContentDigest) -> Result<(), HostError> {
    for journal in [Journal::A, Journal::B] {
        let name = journal.name(scope);
        if entry_type_at(instance.as_fd(), Path::new(&name))?.is_some() {
            return Err(unavailable());
        }
    }
    Ok(())
}

fn read_private(
    instance: &File,
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, HostError> {
    let path = Path::new(name);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(None),
        Some(EntryType::File) => {}
        Some(_) => return Err(unavailable()),
    }
    let file = match open_beneath(instance.as_fd(), path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    let metadata = file.metadata()?;
    if metadata.nlink() != 1 || metadata.len() > max_bytes as u64 {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    (&file)
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != metadata.len() || !same_file_at(instance.as_fd(), path, &file)? {
        return Err(unavailable());
    }
    Ok(Some(bytes))
}

fn write_lock(instance: &File) -> Result<File, HostError> {
    persona_lock(instance, true)
}

fn persona_lock(instance: &File, exclusive: bool) -> Result<File, HostError> {
    let path = Path::new(LOCK);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(HostError::Revoked);
    }
    let lock = open_beneath(
        instance.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    let result = if exclusive {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    };
    result.map_err(|_| conflict())?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(instance.as_fd(), path, &lock)? {
        return Err(HostError::Revoked);
    }
    Ok(lock)
}

fn write_private(instance: &File, name: &str, bytes: &[u8]) -> Result<(), HostError> {
    match write_atomic_at_with_outcome(
        instance.as_fd(),
        OsStr::new(name),
        bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
            "Schreibstatus der Persona-Revision unklar. Lies die aktuelle Revision erneut.".into(),
        )),
    }
}

fn conflict() -> HostError {
    HostError::Busy("Die Personal-UIA-Persona-Revision hat sich geändert.".into())
}

fn unavailable() -> HostError {
    HostError::Storage("Die Personal-UIA-Persona-Historie ist nicht verfügbar.".into())
}

#[cfg(test)]
pub(super) mod tests;
