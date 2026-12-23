//! One coordinator-local Persona history for the installed definition.
pub(super) mod history;

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_agent_dsl::persona::AnniversaryPreference;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, write_atomic_at_with_outcome,
};
use harw_runtime::personal_persona::PersonalPersonaOverrides;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::learning::State;
use crate::personal_uia_provision::open_private;

pub(crate) use history::Page as HistoryPage;
pub(super) use history::page as history_page;

const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEAD_BYTES: usize = 1024;
const LOCK: &str = ".personal-persona.lock";
const VERSION: u8 = 1;

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) revision: u64,
    pub(crate) fields: PersonalPersonaOverrides,
}

/// Who caused a revision. A restoration names its source revision instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Recorded {
    OwnerEdit,
    Import,
    Learned,
    LearnedRemoved,
}

/// One remote request without its content, so a repeated one finds its result.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RequestMark {
    pub(super) id: ContentDigest,
    pub(super) content: ContentDigest,
}

/// The exact reviewed transition stays with each immutable history entry.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    restored_revision: Option<u64>,
    /// Absent in revisions written before commit times were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_at: Option<Timestamp>,
    /// Absent in a restoration and in older entries, see [`history`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Recorded>,
    /// The complete wish at this revision, not a change. None means that the
    /// owner never set one or withdrew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anniversary: Option<AnniversaryPreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<RequestMark>,
}

/// One reviewed owner change on its way into the history.
pub(super) struct Transition {
    pub(super) fields: PersonalPersonaOverrides,
    pub(super) anniversary: Option<AnniversaryPreference>,
    pub(super) receipt: ContentDigest,
    pub(super) restored_revision: Option<u64>,
    pub(super) source: Option<Recorded>,
    pub(super) request: Option<RequestMark>,
}

/// The stored result of one remote request.
pub(super) struct Committed {
    pub(super) revision: u64,
    pub(super) receipt: ContentDigest,
    pub(super) content: ContentDigest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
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

    pub(super) fn revision(&self) -> u64 {
        self.entries.len() as u64
    }

    pub(super) fn current(&self) -> Snapshot {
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

    fn valid_restore(
        &self,
        before: u64,
        source: u64,
        fields: &PersonalPersonaOverrides,
        anniversary: Option<AnniversaryPreference>,
    ) -> bool {
        // The permission to learn stays as it was directly before the restore.
        let expected =
            self.fields_at(source)
                .zip(self.fields_at(before))
                .and_then(|(fields, current)| {
                    fields
                        .with_learning_choice(current.owner().learning_choice.clone())
                        .ok()
                });
        source < before
            && expected.as_ref() == Some(fields)
            && self.anniversary_at(source) == anniversary
    }

    /// The wish is separate from the Persona fields, because no projection and
    /// no model may receive it.
    pub(super) fn anniversary_at(&self, revision: u64) -> Option<AnniversaryPreference> {
        let index = usize::try_from(revision.checked_sub(1)?).ok()?;
        self.entries.get(index)?.anniversary
    }

    pub(super) fn committed(&self, request: ContentDigest) -> Option<Committed> {
        self.entries
            .iter()
            .zip(1_u64..)
            .find_map(|(entry, revision)| {
                let mark = entry.request.filter(|mark| mark.id == request)?;
                Some(Committed {
                    revision,
                    receipt: entry.receipt,
                    content: mark.content,
                })
            })
    }

    pub(super) fn fields_at(&self, revision: u64) -> Option<PersonalPersonaOverrides> {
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
    Ok(load(instance, record)?.current())
}

/// Read for the local owner. This can anchor or migrate an older journal.
pub(super) fn load(instance: &File, record: &PersonalUiaRecord) -> Result<Ledger, HostError> {
    read(instance, scope(record)?)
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
    let ledger = peek(instance, record)?;
    Ok((ledger.current(), ledger.learning))
}

/// The whole committed history under the same rule as [`peek_learning`].
pub(super) fn peek(instance: &File, record: &PersonalUiaRecord) -> Result<Ledger, HostError> {
    committed(instance, scope(record)?)?.ok_or_else(unavailable)
}

/// None means that only an explicit local read may adopt the stored data.
fn committed(instance: &File, scope: ContentDigest) -> Result<Option<Ledger>, HostError> {
    let head = read_head(instance, scope)?;
    let ledger = match &head {
        Some(head) if head.journal != Some(Journal::Legacy) => read_committed(instance, head)?,
        Some(_) => return Ok(None),
        None => {
            require_no_alternates(instance, scope)?;
            if entry_type_at(instance.as_fd(), Path::new(&Journal::Legacy.name(scope)))?.is_some() {
                return Ok(None);
            }
            Ledger::empty(scope)
        }
    };
    if read_head(instance, scope)? != head {
        return Err(conflict());
    }
    Ok(Some(ledger))
}

/// The learning approvals that have not expired, under the same rule as
/// [`peek_learning`].
pub(crate) fn learning_policies(
    instance: &File,
    record: &PersonalUiaRecord,
) -> Result<usize, HostError> {
    Ok(peek_learning(instance, record)?
        .1
        .live_policies(Timestamp::now()))
}

/// First step of a definition change. The caller holds the exclusive catalog
/// lock and publishes `next` afterwards. Until then this copy is a draft and
/// the earlier journal stays the valid one.
///
/// Entries, wishes, request marks, learned values and notes are copied as they
/// are. The earlier journal is never removed.
pub(crate) fn rebind(
    instance: &File,
    current: &PersonalUiaRecord,
    next: &PersonalUiaRecord,
) -> Result<(), HostError> {
    let same_binding = current.instance == next.instance
        && current.coordinator_node == next.coordinator_node
        && current.coordinator_key == next.coordinator_key
        && current.canonical_session == next.canonical_session
        && current.definition.id == next.definition.id;
    let (from, to) = (scope(current)?, scope(next)?);
    if !same_binding || from == to {
        return Err(HostError::Revoked);
    }
    let _lock = write_lock(instance)?;
    let (_, mut ledger) = under_write_lock(instance, from)?;
    ledger.scope = to;
    ledger.learning.validate(ledger.revision())?;
    let bytes = encode_ledger(&ledger)?;
    // No published record ever named this scope. A file here comes from an
    // attempt that ended early, so a damaged one must not block the next.
    let draft = read_head(instance, to)
        .ok()
        .flatten()
        .and_then(|head| head.journal);
    let slot = Journal::alternate(draft);
    write_private(instance, &slot.name(to), &bytes)?;
    let head = Head::new(&ledger, Some(slot), &bytes);
    write_head(instance, &head)?;
    let stored = read_head(instance, to)?.ok_or_else(unavailable)?;
    if stored != head || read_committed(instance, &stored)?.revision() != ledger.revision() {
        return Err(unavailable());
    }
    Ok(())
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
    let ledger = committed(instance, scope)?.ok_or_else(conflict)?;
    if ledger.current() != *expected {
        return Err(HostError::Revoked);
    }
    action()
}

#[cfg(test)]
pub(super) fn fields_at(
    instance: &File,
    record: &PersonalUiaRecord,
    revision: u64,
) -> Result<PersonalPersonaOverrides, HostError> {
    load(instance, record)?
        .fields_at(revision)
        .ok_or(HostError::NotFound)
}

/// An owner edit or a restoration that leaves the anniversary wish alone.
#[cfg(test)]
pub(super) fn append(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    restored_revision: Option<u64>,
) -> Result<Snapshot, HostError> {
    let anniversary = load(instance, record)?.anniversary_at(expected.revision);
    append_transition(
        instance,
        instance_path,
        record,
        (expected, anniversary),
        Transition {
            fields,
            anniversary,
            receipt,
            restored_revision,
            source: restored_revision.is_none().then_some(Recorded::OwnerEdit),
            request: None,
        },
        &|| true,
    )
}

/// Persist the complete candidate to the inactive slot before advancing
/// the private head. The existing journal remains intact until publication.
/// `expected` is the reviewed revision with its anniversary wish.
pub(super) fn append_transition(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    (expected, expected_anniversary): (&Snapshot, Option<AnniversaryPreference>),
    transition: Transition,
    live: &dyn Fn() -> bool,
) -> Result<Snapshot, HostError> {
    publish_checked(instance, instance_path, record, live, |ledger| {
        let Transition {
            fields,
            anniversary,
            receipt,
            restored_revision,
            source,
            request,
        } = transition;
        if ledger.current() != *expected
            || ledger.anniversary_at(expected.revision) != expected_anniversary
            || request.is_some_and(|mark| ledger.committed(mark.id).is_some())
            || match restored_revision {
                None => fields == expected.fields && anniversary == expected_anniversary,
                Some(source) => {
                    !ledger.valid_restore(expected.revision, source, &fields, anniversary)
                }
            }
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
            recorded_at: Some(Timestamp::now()),
            source,
            anniversary,
            request,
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
            let learned = fields
                .preferences()
                .iter()
                .any(|row| !expected.fields.preferences().contains(row));
            let anniversary = ledger.anniversary_at(expected.revision);
            state.record_version(ledger.revision() + 1, fields.preferences())?;
            ledger.entries.push(Revision {
                fields,
                receipt,
                restored_revision: None,
                recorded_at: Some(Timestamp::now()),
                source: Some(if learned {
                    Recorded::Learned
                } else {
                    Recorded::LearnedRemoved
                }),
                anniversary,
                request: None,
            });
        }
        ledger.learning = state;
        Ok(())
    })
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
            !ledger.valid_restore(before as u64, source, &restored, entry.anniversary)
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

pub(super) fn read_private(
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

pub(super) fn write_lock(instance: &File) -> Result<File, HostError> {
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

pub(super) fn write_private(instance: &File, name: &str, bytes: &[u8]) -> Result<(), HostError> {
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

#[cfg(test)]
mod rebind_tests {
    use serde_json::json;

    use super::{
        tests::{fixture, private_fixture_dir},
        *,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// The same instance on the next revision of its definition.
    fn following(record: &PersonalUiaRecord) -> TestResult<PersonalUiaRecord> {
        let mut next = record.clone();
        next.definition.revision = next.definition.revision.checked_add(1).ok_or("revision")?;
        next.definition.digest = ContentDigest::of(b"next compiled base");
        next.config_revision = next.config_revision.checked_add(1).ok_or("revision")?;
        Ok(next)
    }

    fn change(
        instance: &File,
        path: &Path,
        record: &PersonalUiaRecord,
        name: &str,
        anniversary: Option<AnniversaryPreference>,
    ) -> TestResult<Snapshot> {
        let ledger = load(instance, record)?;
        let before = ledger.current();
        let wish = ledger.anniversary_at(before.revision);
        let receipt = ContentDigest::of(name.as_bytes());
        Ok(append_transition(
            instance,
            path,
            record,
            (&before, wish),
            Transition {
                fields: PersonalPersonaOverrides::new(Some(name.to_owned()), None, None)?,
                anniversary,
                receipt,
                restored_revision: None,
                source: Some(Recorded::OwnerEdit),
                request: Some(RequestMark {
                    id: receipt,
                    content: ContentDigest::of(b"content"),
                }),
            },
            &|| true,
        )?)
    }

    /// One learned value, one approval, one pin and one note.
    fn learned() -> TestResult<State> {
        let source = ContentDigest::of(b"message");
        let other = ContentDigest::of(b"other");
        let slot = json!({"field": "communication-style", "scope": "converse"});
        let claim = json!({
            "field": "personality_profile",
            "text": "Likes old maps",
            "reason": "The owner said so.",
            "sources": [{"kind": "owner_entry"}],
            "assertion": "stated",
            "scope": "instance",
            "observed_at": Timestamp::UNIX_EPOCH,
            "sensitivity": "normal",
            "destination": "owner",
            "state": "active",
        });
        let note: harw_runtime::personal_persona::claim::Claim =
            serde_json::from_value(claim.clone())?;
        Ok(serde_json::from_value(json!({
            "generation": 3,
            "paused": true,
            "policies": [{
                "slot": slot,
                "binding": other,
                "code": other,
                "mode": "automatic",
                "expires_at": Timestamp::MAX,
                "remaining": 3,
                "interval_seconds": 1,
                "allow_model": false,
                "processor": null,
            }],
            "pins": ["interests"],
            "checks": [{
                "id": source,
                "witness": other,
                "slot": slot,
                "evidence": {"kind": "owner-message", "sequence": 1, "message": source},
                "policy": other,
                "checked_at": Timestamp::UNIX_EPOCH,
                "before": 0,
                "after": 1,
                "verdict": "applied",
                "receipt": other,
            }],
            "records": {source.to_string(): {
                "source": source,
                "scope": "converse",
                "value": "concise",
                "explicit": true,
            }},
            "versions": {"1": [source]},
            "claims": {note.id()?.to_string(): claim},
        }))?)
    }

    /// Everything of a ledger except the scope that names its definition.
    fn content(instance: &File, record: &PersonalUiaRecord) -> TestResult<serde_json::Value> {
        let mut value = serde_json::to_value(peek(instance, record)?)?;
        value["scope"] = json!(null);
        Ok(value)
    }

    #[test]
    fn a_new_definition_keeps_history_wish_marks_and_learning() -> TestResult {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let record = fixture()?;
        let next = following(&record)?;
        change(
            &instance,
            folder.path(),
            &record,
            "Mira",
            Some(AnniversaryPreference::Notify),
        )?;
        {
            let _lock = write_lock(&instance)?;
            let (head, mut ledger) = under_write_lock(&instance, scope(&record)?)?;
            ledger.learning = learned()?;
            ledger.learning.validate(ledger.revision())?;
            let bytes = encode_ledger(&ledger)?;
            let slot = Journal::alternate(head.journal);
            write_private(&instance, &slot.name(scope(&record)?), &bytes)?;
            write_head(&instance, &Head::new(&ledger, Some(slot), &bytes))?;
        }
        change(&instance, folder.path(), &record, "Nora", None)?;
        let before = content(&instance, &record)?;
        assert_eq!(before["entries"].as_array().map(Vec::len), Some(2));

        rebind(&instance, &record, &next)?;
        assert_eq!(content(&instance, &next)?, before);
        assert_eq!(content(&instance, &record)?, before);
        assert_eq!(
            peek(&instance, &next)?.current().fields.name(),
            Some("Nora")
        );
        assert!(
            peek(&instance, &next)?
                .committed(ContentDigest::of(b"Mira"))
                .is_some()
        );

        // Until the record is published the earlier journal goes on, and the
        // next attempt replaces the draft.
        change(&instance, folder.path(), &record, "Ada", None)?;
        rebind(&instance, &record, &next)?;
        assert_eq!(content(&instance, &next)?, content(&instance, &record)?);
        Ok(())
    }

    #[test]
    fn an_untouched_persona_gets_its_own_head() -> TestResult {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let record = fixture()?;
        let next = following(&record)?;
        rebind(&instance, &record, &next)?;
        assert!(read_head(&instance, scope(&next)?)?.is_some());
        assert_eq!(peek(&instance, &next)?.revision(), 0);
        Ok(())
    }

    #[test]
    fn an_interrupted_draft_never_blocks_the_next_attempt() -> TestResult {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let record = fixture()?;
        let next = following(&record)?;
        let to = scope(&next)?;
        change(&instance, folder.path(), &record, "Mira", None)?;
        let expected = content(&instance, &record)?;

        // A journal without a head.
        write_private(&instance, &Journal::A.name(to), b"{")?;
        assert!(peek(&instance, &next).is_err());
        rebind(&instance, &record, &next)?;
        assert_eq!(content(&instance, &next)?, expected);

        // A head whose journal has other content.
        let slot = read_head(&instance, to)?
            .and_then(|head| head.journal)
            .ok_or("draft")?;
        write_private(&instance, &slot.name(to), b"{}")?;
        assert!(peek(&instance, &next).is_err());
        rebind(&instance, &record, &next)?;
        assert_eq!(content(&instance, &next)?, expected);

        // A head that nobody can read.
        write_private(&instance, &head_name(to), b"{")?;
        rebind(&instance, &record, &next)?;
        assert_eq!(content(&instance, &next)?, expected);
        Ok(())
    }

    #[test]
    fn a_busy_journal_or_another_binding_changes_nothing() -> TestResult {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let record = fixture()?;
        let next = following(&record)?;
        change(&instance, folder.path(), &record, "Mira", None)?;
        let busy = write_lock(&instance)?;
        assert!(matches!(
            rebind(&instance, &record, &next),
            Err(HostError::Busy(_))
        ));
        drop(busy);
        let mut other_session = next.clone();
        other_session.canonical_session = harw_types::SessionId::try_from_str("other-session")?;
        let mut other_id = next.clone();
        other_id.definition.id = "harwness.agent.other-uia@1".to_owned();
        for refused in [&other_session, &other_id, &record] {
            assert!(rebind(&instance, &record, refused).is_err());
        }
        for target in [&next, &other_session, &other_id] {
            assert!(read_head(&instance, scope(target)?)?.is_none());
        }
        assert_eq!(current(&instance, &record)?.fields.name(), Some("Mira"));
        Ok(())
    }
}
