//! One encrypted file with the private state of one assistant. Every frame is
//! sealed for the recovery key of the memory backup under its own position,
//! so a truncated, reordered or spliced file is refused. Names and sizes of
//! entries are readable only with that key.
//!
//! The table below decides for both directions what a backup may contain.
//! Local seeds, rights and standing consents are never part of it, and a name
//! that this build does not know is reported instead of carried.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Component, Path, PathBuf},
};

use data_encoding::BASE64URL_NOPAD;
use harw_fsutil::{
    OpenMode, ensure_owned_directory, entry_type_at, open_beneath, open_dir_nofollow,
};
use harw_protocol::uia::AssistantCapability;
use harw_secrets::SecretRecord;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaRecord, PersonalUiaState},
};
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use super::{
    ISOLATED, PROJECT_PARTS, TRANSCRIPTS,
    retirement::{OpenWorkState, WorkKind},
};
use crate::personal_uia_memory::{self, custody::RecoveryKey};

pub(super) const FORMAT: &str = "harw.personal-uia.backup/v1";
const MAGIC: &[u8] = b"harw.personal-uia.backup/v1\n";
const PURPOSE: &str = "assistant-backup";

const CHUNK: usize = 1024 * 1024;
/// Clear part header and clear envelope header of one frame.
const MAX_HEAD: usize = 64 * 1024;
const MAX_MANIFEST: usize = 4 * 1024 * 1024;
const MAX_CIPHERTEXT: usize = MAX_MANIFEST + 2 * MAX_HEAD;
pub(super) const MAX_ENTRIES: usize = 32_768;
const MAX_ENTRY: u64 = 512 * 1024 * 1024;
const MAX_TOTAL: u64 = 4 * 1024 * 1024 * 1024;
/// Entries whose seal changes are held in memory as a whole.
pub(super) const MAX_WHOLE: u64 = 64 * 1024 * 1024;
const MAX_PATH: usize = 512;
pub(super) const MAX_DEPTH: usize = 8;
const MAX_FORGOTTEN: usize = 16_384;

const DAMAGED: &str =
    "Die Sicherung ist beschädigt oder der Wiederherstellungsschlüssel passt nicht.";
const OTHER_VERSION: &str = "Diese Datei ist keine Sicherung eines Assistenten in dieser Fassung.";
const TOO_LARGE: &str = "Der Assistent ist für eine Sicherung zu groß.";
const CHANGED: &str =
    "Der Zustand hat sich während der Sicherung geändert. Erstelle eine neue Vorschau.";
const PLACE: &str = "Gib einen absoluten Pfad in einem vorhandenen eigenen Ordner an, in den sonst niemand schreiben kann.";
const INSIDE_HOME: &str = "Sicherung und Wiederherstellungsschlüssel müssen außerhalb des Harwness-Verzeichnisses liegen.";
const TOGETHER: &str =
    "Sicherung und Wiederherstellungsschlüssel müssen in getrennten Ordnern liegen.";
const TAKEN: &str = "Diese Datei gibt es schon. Sie wird nicht überschrieben.";
const MISSING: &str = "Diese Sicherung gibt es nicht.";

pub(super) fn denied(text: &str) -> HostError {
    HostError::Denied(text.into())
}

fn damaged() -> HostError {
    denied(DAMAGED)
}

pub(super) fn changed() -> HostError {
    HostError::Busy(CHANGED.into())
}

/// Private work staged by this restore. It is never part of a backup.
pub(super) const STAGING: &str = ".restore-v1";
/// Data that a restore replaced. Only the owner removes it.
pub(super) const REPLACED: &str = ".before-restore-";

const TREES: [&str; 8] = [
    "transcripts",
    "approvals",
    "approval-answers",
    "jobs",
    "assistant-triggers",
    "work-origins",
    "work-requests",
    RUNTIME,
];
const RUNTIME: &str = "notebook-runtime";
const PLAIN_FILES: [&str; 2] = [".personal-conversation-memory.json", "retirement-v1.json"];
const NOTEBOOK: (&str, &str) = ("personal-notebook.v1", "workbench");
/// The seal of each file names the purpose of its store. Those constants are
/// private to the stores. A wrong name here refuses the file, because the
/// custody compares it with the recorded binding.
const SEALED: [(&str, &str); 9] = [
    ("threads-v1.sealed", "threads"),
    ("thread-checkpoints-v1.sealed", "thread-checkpoints"),
    (
        "conversation-checkpoint-v1.sealed",
        "conversation-checkpoint",
    ),
    ("outreach-v1.sealed", "outreach"),
    ("requested-reminders-v1.sealed", "requested-reminders"),
    ("security-notices-v1.sealed", "security-notices"),
    (
        "assistant-policy-budget-v1.sealed",
        "assistant-policy-budget",
    ),
    ("chat-settings-v1.sealed", "chat-settings"),
    (".personal-persona-examples.sealed", "persona-examples"),
];
/// Results of notebook checks inside the job files of `notebook-runtime`.
const RESULT_PURPOSE: &str = "workbench-result";
const MAX_RESULT: usize = 64 * 1024;
const MEMORY: &str = "memory";
const SIDECARS: [&str; 4] = ["avatar", "policy", "work", "read"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EntryKind {
    /// Copied byte by byte.
    Plain,
    /// One whole value of a local custodian.
    Sealed,
    /// A routing prefix followed by one sealed value.
    Notebook,
    /// JSON that can contain sealed results.
    Runtime,
    /// The hosted memory in the format of its own backup.
    Memory,
    /// Owner choices next to the catalog record.
    Sidecar,
}

/// What happens to one name directly below the instance directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Name {
    Tree,
    /// A plain file, or a directory of plain files.
    Persona,
    File(EntryKind),
    /// Carried only through the memory store itself.
    Memory,
    /// Memories of isolated projects. They never leave this host, and only
    /// their number is named.
    Projects,
    /// Known and left out on purpose, listed under this category.
    LeftOut(&'static str),
    /// Locks, unfinished writes and other work without any state.
    Skipped,
    Unknown,
}

fn passing(name: &str) -> bool {
    name.ends_with(".lock")
        || name.ends_with(".lease")
        || (name.starts_with('.') && name.ends_with(".tmp"))
}

/// The first assistant of a profile shares its directory with the catalog and
/// the directories of all others. Those two are never touched.
pub(super) fn shared_name(name: &str, legacy: bool) -> bool {
    legacy && matches!(name, "catalog" | "instances")
}

pub(super) fn classify(name: &str, legacy: bool) -> Name {
    if passing(name) || name == STAGING || name.starts_with(REPLACED) || shared_name(name, legacy) {
        return Name::Skipped;
    }
    if TREES.contains(&name) {
        return Name::Tree;
    }
    if PLAIN_FILES.contains(&name) {
        return Name::File(EntryKind::Plain);
    }
    if name == NOTEBOOK.0 {
        return Name::File(EntryKind::Notebook);
    }
    if SEALED.iter().any(|(file, _)| *file == name) {
        return Name::File(EntryKind::Sealed);
    }
    if name.starts_with("persona-") {
        return Name::Persona;
    }
    if name.starts_with("memory-spaces-") || name.starts_with(".memory-floor-") {
        return Name::Memory;
    }
    match name {
        "grants" => Name::LeftOut("device_grants"),
        "memory-disclosures" => Name::LeftOut("standing_consents"),
        "assistant-policy-access-v1.sealed" => Name::LeftOut("policy_devices"),
        ".personal-persona-editors.json" => Name::LeftOut("persona_editors"),
        "diagnosis-requester.json" => Name::LeftOut("diagnosis_permission"),
        // Records and segments use the keys of their own store, which cannot
        // hand them over yet.
        "chat-attachments-v1" => Name::LeftOut("chat_attachments"),
        // The file also holds a standing approval, and an older copy could
        // repeat a day and send the same sources again.
        "personal-reflection-v1.sealed" => Name::LeftOut("look_back"),
        "chat-tools-used-v1.sealed" => Name::LeftOut("chat_tools_used"),
        // An older copy could start an action again that was already confirmed.
        "chat-confirmations-v1.sealed" => Name::LeftOut("chat_confirmations"),
        "turn-metrics-v1.sealed" => Name::LeftOut("turn_metrics"),
        // An older copy could offer a change again that was already made.
        "intents-v1.sealed" => Name::LeftOut("intent_proposals"),
        // An older copy could decide an event again.
        "wake-decisions-v1.sealed" => Name::LeftOut("wake_decisions"),
        PROJECT_PARTS => Name::Projects,
        _ if name.starts_with(".uia-key-") => Name::LeftOut("local_keys"),
        _ => Name::Unknown,
    }
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH
        && !path.contains('\0')
        && path.split('/').count() <= MAX_DEPTH
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The kind of a relative path that a backup may contain, None for any other.
pub(super) fn entry_kind(path: &str) -> Option<EntryKind> {
    if !safe_path(path) || path.split('/').any(passing) {
        return None;
    }
    let (first, rest) = match path.split_once('/') {
        Some((first, rest)) => (first, Some(rest)),
        None => (path, None),
    };
    // The conversations of isolated projects stay where their memory is.
    if first == TRANSCRIPTS && rest.and_then(|rest| rest.split('/').next()) == Some(ISOLATED) {
        return None;
    }
    match (classify(first, false), rest) {
        (Name::Tree, Some(rest)) if first == RUNTIME && rest.ends_with(".json") => {
            Some(EntryKind::Runtime)
        }
        (Name::Tree, Some(_)) | (Name::Persona, _) => Some(EntryKind::Plain),
        (Name::File(kind), None) => Some(kind),
        _ => None,
    }
}

fn admitted(path: &str, kind: EntryKind) -> bool {
    match kind {
        EntryKind::Memory => path == MEMORY,
        EntryKind::Sidecar => SIDECARS.contains(&path),
        _ => entry_kind(path) == Some(kind),
    }
}

/// Moves one sealed value between two keys, or only checks it.
pub(super) type Reseal<'a> =
    &'a mut dyn FnMut(&str, &SecretRecord) -> Result<SecretRecord, HostError>;

/// Pass every sealed value of an entry through `change`. Everything else in
/// the entry keeps its exact bytes.
pub(super) fn reseal(
    kind: EntryKind,
    path: &str,
    bytes: &[u8],
    change: Reseal<'_>,
) -> Result<Vec<u8>, HostError> {
    match kind {
        EntryKind::Sealed => {
            let purpose = SEALED
                .iter()
                .find_map(|(file, purpose)| (*file == path).then_some(*purpose))
                .ok_or_else(damaged)?;
            reseal_value(purpose, bytes, change)
        }
        EntryKind::Notebook => {
            let length = bytes
                .first_chunk::<4>()
                .map(|length| u32::from_be_bytes(*length))
                .and_then(|length| usize::try_from(length).ok()?.checked_add(4))
                .filter(|length| *length <= bytes.len())
                .ok_or_else(damaged)?;
            let (prefix, sealed) = bytes.split_at(length);
            let mut output = prefix.to_vec();
            output.extend(reseal_value(NOTEBOOK.1, sealed, change)?);
            Ok(output)
        }
        EntryKind::Runtime => reseal_results(bytes, change),
        EntryKind::Plain | EntryKind::Memory | EntryKind::Sidecar => Ok(bytes.to_vec()),
    }
}

fn reseal_value(purpose: &str, bytes: &[u8], change: Reseal<'_>) -> Result<Vec<u8>, HostError> {
    let sealed: SecretRecord = serde_json::from_slice(bytes).map_err(|_| damaged())?;
    serde_json::to_vec(&change(purpose, &sealed)?).map_err(|_| damaged())
}

fn sealed_result(text: &str) -> Option<SecretRecord> {
    if text.is_empty() || text.len() > MAX_RESULT {
        return None;
    }
    let bytes = BASE64URL_NOPAD.decode(text.as_bytes()).ok()?;
    let sealed: SecretRecord = serde_json::from_slice(&bytes).ok()?;
    let own = format!("uia-{RESULT_PURPOSE}/");
    sealed
        .key_id
        .as_deref()
        .is_some_and(|id| id.starts_with(&own))
        .then_some(sealed)
}

/// Exchange only the exact strings, so that work IDs, digests and fences of
/// the job keep their bytes. A damaged job file travels as it is, and its
/// store judges it as before.
fn reseal_results(bytes: &[u8], change: Reseal<'_>) -> Result<Vec<u8>, HostError> {
    fn collect(value: &Value, found: &mut BTreeMap<String, SecretRecord>) {
        match value {
            Value::String(text) => {
                if let Some(sealed) = sealed_result(text) {
                    found.insert(text.clone(), sealed);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
            Value::Object(fields) => fields.values().for_each(|field| collect(field, found)),
            _ => {}
        }
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(bytes.to_vec());
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Ok(bytes.to_vec());
    };
    let mut found = BTreeMap::new();
    collect(&value, &mut found);
    let mut output = text.to_owned();
    for (old, sealed) in found {
        let sealed = change(RESULT_PURPOSE, &sealed)?;
        let sealed = serde_json::to_vec(&sealed).map_err(|_| damaged())?;
        let old = format!("\"{old}\"");
        // The alphabet of the encoding needs no escape in JSON.
        if !output.contains(&old) {
            return Err(damaged());
        }
        output = output.replace(&old, &format!("\"{}\"", BASE64URL_NOPAD.encode(&sealed)));
    }
    Ok(output.into_bytes())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EntryRow {
    pub(super) path: String,
    pub(super) kind: EntryKind,
    pub(super) len: u64,
    pub(super) digest: ContentDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MemoryRow {
    pub(super) revision: u64,
    pub(super) digest: ContentDigest,
}

/// Evidence of a device right at the time of the backup. A restore never
/// grants anything from it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GrantRow {
    pub(super) device: DeviceId,
    pub(super) revision: NonZeroU64,
    pub(super) revoked: bool,
    pub(super) expires_at: Timestamp,
    pub(super) capabilities: Vec<AssistantCapability>,
}

/// Work without a final result at the time of the backup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkRow {
    pub(super) work: String,
    pub(super) kind: WorkKind,
    pub(super) state: OpenWorkState,
    pub(super) attempt: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    pub(super) format: String,
    pub(super) created_at: Timestamp,
    pub(super) record: PersonalUiaRecord,
    pub(super) epoch: NonZeroU64,
    pub(super) entries: Vec<EntryRow>,
    pub(super) sidecars: Vec<EntryRow>,
    pub(super) memory: Option<MemoryRow>,
    pub(super) grants: Vec<GrantRow>,
    pub(super) grant_revision: Option<NonZeroU64>,
    /// None = the open work was not readable. That is not an empty list.
    pub(super) open_work: Option<Vec<WorkRow>>,
    pub(super) forgotten: BTreeMap<ContentDigest, NonZeroU64>,
    pub(super) not_included: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "part", rename_all = "snake_case")]
enum Part {
    Entry {
        path: String,
        kind: EntryKind,
        offset: u64,
        last: bool,
    },
    Manifest,
}

fn frame_scope(id: &[u8; 32], index: u64) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(&(FORMAT, id, index))
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| damaged())
}

fn finished(digest: &blake3::Hasher) -> ContentDigest {
    ContentDigest::of(digest.finalize().as_bytes())
}

pub(super) struct Writer<'a, W> {
    output: W,
    key: &'a RecoveryKey,
    id: [u8; 32],
    index: u64,
    total: u64,
    digest: blake3::Hasher,
}

impl<'a, W: Write> Writer<'a, W> {
    pub(super) fn new(output: W, key: &'a RecoveryKey) -> Result<Self, HostError> {
        let mut id = [0; 32];
        getrandom::fill(&mut id)
            .map_err(|_| HostError::Storage("Kein Zufall für die Sicherung verfügbar.".into()))?;
        let mut writer = Self {
            output,
            key,
            id,
            index: 0,
            total: 0,
            digest: blake3::Hasher::new(),
        };
        writer.put(MAGIC)?;
        writer.put(&id)?;
        Ok(writer)
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        self.output.write_all(bytes)?;
        self.digest.update(bytes);
        Ok(())
    }

    fn block(&mut self, bytes: &[u8], max: usize) -> Result<(), HostError> {
        let length = u32::try_from(bytes.len())
            .ok()
            .filter(|_| bytes.len() <= max)
            .ok_or_else(|| denied(TOO_LARGE))?;
        self.put(&length.to_be_bytes())?;
        self.put(bytes)
    }

    fn frame(&mut self, part: &Part, payload: &[u8]) -> Result<(), HostError> {
        let head = serde_json::to_vec(part).map_err(|_| damaged())?;
        let length = u32::try_from(head.len())
            .ok()
            .filter(|_| head.len() <= MAX_HEAD)
            .ok_or_else(|| denied(TOO_LARGE))?;
        let mut plain = Zeroizing::new(Vec::with_capacity(4 + head.len() + payload.len()));
        plain.extend_from_slice(&length.to_be_bytes());
        plain.extend_from_slice(&head);
        plain.extend_from_slice(payload);
        let scope = frame_scope(&self.id, self.index)?;
        let mut sealed = self.key.seal(PURPOSE, scope.as_bytes(), &plain)?;
        // Ciphertext in JSON would take about four times its size.
        let ciphertext = std::mem::take(&mut sealed.ciphertext);
        let envelope = serde_json::to_vec(&sealed).map_err(|_| damaged())?;
        self.block(&envelope, MAX_HEAD)?;
        self.block(&ciphertext, MAX_CIPHERTEXT)?;
        self.index += 1;
        Ok(())
    }

    /// Copy exactly `len` bytes. A source that is shorter or longer changed.
    pub(super) fn entry(
        &mut self,
        path: &str,
        kind: EntryKind,
        source: &mut dyn Read,
        len: u64,
    ) -> Result<EntryRow, HostError> {
        self.total = self.total.saturating_add(len);
        if !admitted(path, kind) {
            return Err(damaged());
        }
        if len > MAX_ENTRY
            || self.total > MAX_TOTAL
            || (kind != EntryKind::Plain && len > MAX_WHOLE)
        {
            return Err(denied(TOO_LARGE));
        }
        let mut digest = blake3::Hasher::new();
        let mut buffer = Zeroizing::new(vec![0; CHUNK]);
        let mut offset = 0;
        loop {
            let size = usize::try_from(len - offset).map_or(CHUNK, |rest| rest.min(CHUNK));
            let chunk = &mut buffer[..size];
            source.read_exact(chunk).map_err(|_| changed())?;
            digest.update(chunk);
            let last = offset + size as u64 == len;
            let part = Part::Entry {
                path: path.to_owned(),
                kind,
                offset,
                last,
            };
            self.frame(&part, chunk)?;
            offset += size as u64;
            if last {
                break;
            }
        }
        if source.read(&mut [0; 1])? != 0 {
            return Err(changed());
        }
        Ok(EntryRow {
            path: path.to_owned(),
            kind,
            len,
            digest: finished(&digest),
        })
    }

    pub(super) fn memory(&mut self, revision: u64, bytes: &[u8]) -> Result<MemoryRow, HostError> {
        let row = self.entry(
            MEMORY,
            EntryKind::Memory,
            &mut { bytes },
            bytes.len() as u64,
        )?;
        Ok(MemoryRow {
            revision,
            digest: row.digest,
        })
    }

    /// The manifest always ends the file.
    pub(super) fn finish(mut self, manifest: &Manifest) -> Result<(W, ContentDigest), HostError> {
        let bytes = Zeroizing::new(serde_json::to_vec(manifest).map_err(|_| damaged())?);
        if bytes.len() > MAX_MANIFEST
            || manifest.entries.len() > MAX_ENTRIES
            || manifest.forgotten.len() > MAX_FORGOTTEN
        {
            return Err(denied(TOO_LARGE));
        }
        self.frame(&Part::Manifest, &bytes)?;
        self.output.flush()?;
        Ok((self.output, finished(&self.digest)))
    }
}

/// Bytes of one entry in their order. Only plain entries come in parts.
pub(super) struct Piece<'a> {
    pub(super) path: &'a str,
    pub(super) kind: EntryKind,
    pub(super) first: bool,
    pub(super) last: bool,
    pub(super) bytes: &'a [u8],
}

/// A backup whose every frame, value and digest was checked.
pub(super) struct Verified {
    pub(super) manifest: Manifest,
    /// Digest of the exact file.
    pub(super) digest: ContentDigest,
    pub(super) memory: Option<Vec<u8>>,
    pub(super) sidecars: Vec<(String, Vec<u8>)>,
}

struct Frames<'a> {
    input: &'a mut dyn Read,
    key: &'a RecoveryKey,
    id: [u8; 32],
    index: u64,
    digest: blake3::Hasher,
}

impl Frames<'_> {
    fn take(&mut self, bytes: &mut [u8]) -> Result<(), HostError> {
        self.input.read_exact(bytes).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                damaged()
            } else {
                error.into()
            }
        })?;
        self.digest.update(bytes);
        Ok(())
    }

    fn block(&mut self, max: usize) -> Result<Vec<u8>, HostError> {
        let mut length = [0; 4];
        self.take(&mut length)?;
        let length = usize::try_from(u32::from_be_bytes(length))
            .ok()
            .filter(|length| (1..=max).contains(length))
            .ok_or_else(damaged)?;
        let mut bytes = vec![0; length];
        self.take(&mut bytes)?;
        Ok(bytes)
    }

    fn next(&mut self) -> Result<(Part, Zeroizing<Vec<u8>>), HostError> {
        let envelope = self.block(MAX_HEAD)?;
        let mut sealed: SecretRecord = serde_json::from_slice(&envelope).map_err(|_| damaged())?;
        if !sealed.ciphertext.is_empty() {
            return Err(damaged());
        }
        sealed.ciphertext = self.block(MAX_CIPHERTEXT)?;
        let scope = frame_scope(&self.id, self.index)?;
        let mut plain = self
            .key
            .open(PURPOSE, scope.as_bytes(), &sealed)
            .map_err(|_| damaged())?;
        self.index += 1;
        let length = plain
            .first_chunk::<4>()
            .and_then(|length| usize::try_from(u32::from_be_bytes(*length)).ok())
            .filter(|length| *length <= MAX_HEAD)
            .ok_or_else(damaged)?;
        let head = plain.get(4..4 + length).ok_or_else(damaged)?;
        let part = serde_json::from_slice(head).map_err(|_| damaged())?;
        plain.drain(..4 + length);
        Ok((part, plain))
    }
}

struct Current {
    path: String,
    kind: EntryKind,
    offset: u64,
    digest: blake3::Hasher,
    whole: Vec<u8>,
}

/// Check a complete backup and pass its entries to `sink`. The caller acts on
/// what the sink received only after this returned without an error.
pub(super) fn verify(
    input: &mut dyn Read,
    key: &RecoveryKey,
    sink: &mut dyn FnMut(Piece<'_>) -> Result<(), HostError>,
) -> Result<Verified, HostError> {
    let mut frames = Frames {
        input,
        key,
        id: [0; 32],
        index: 0,
        digest: blake3::Hasher::new(),
    };
    let mut magic = [0; MAGIC.len()];
    frames.take(&mut magic).map_err(|_| denied(OTHER_VERSION))?;
    if magic != MAGIC {
        return Err(denied(OTHER_VERSION));
    }
    let mut id = [0; 32];
    frames.take(&mut id)?;
    frames.id = id;

    let mut check = |purpose: &str, sealed: &SecretRecord| -> Result<_, HostError> {
        key.check(purpose, sealed).map_err(|_| damaged())?;
        Ok(sealed.clone())
    };
    let mut entries = Vec::new();
    let mut sidecar_rows = Vec::new();
    let mut memory_row = None;
    let mut memory = None;
    let mut sidecars = Vec::new();
    let mut seen = BTreeSet::new();
    let mut total = 0_u64;
    let mut current: Option<Current> = None;
    let manifest = loop {
        let (part, payload) = frames.next()?;
        let (path, kind, offset, last) = match part {
            Part::Entry {
                path,
                kind,
                offset,
                last,
            } => (path, kind, offset, last),
            Part::Manifest => {
                if current.is_some() || payload.len() > MAX_MANIFEST {
                    return Err(damaged());
                }
                break serde_json::from_slice::<Manifest>(&payload)
                    .map_err(|_| denied(OTHER_VERSION))?;
            }
        };
        let mut entry = match current.take() {
            Some(entry) if entry.path == path && entry.kind == kind && entry.offset == offset => {
                entry
            }
            None if offset == 0
                && admitted(&path, kind)
                && seen.len() < MAX_ENTRIES + SIDECARS.len() + 1
                && seen.insert((
                    kind == EntryKind::Memory,
                    kind == EntryKind::Sidecar,
                    path.clone(),
                )) =>
            {
                Current {
                    path,
                    kind,
                    offset,
                    digest: blake3::Hasher::new(),
                    whole: Vec::new(),
                }
            }
            _ => return Err(damaged()),
        };
        let size = payload.len() as u64;
        entry.offset += size;
        total = total.saturating_add(size);
        if payload.len() > CHUNK
            || (payload.is_empty() && !(last && offset == 0))
            || entry.offset > MAX_ENTRY
            || total > MAX_TOTAL
            || (kind != EntryKind::Plain && entry.offset > MAX_WHOLE)
        {
            return Err(damaged());
        }
        entry.digest.update(&payload);
        if kind == EntryKind::Plain {
            sink(Piece {
                path: &entry.path,
                kind,
                first: offset == 0,
                last,
                bytes: &payload,
            })?;
        } else {
            entry.whole.extend_from_slice(&payload);
        }
        if !last {
            current = Some(entry);
            continue;
        }
        let row = EntryRow {
            path: entry.path,
            kind,
            len: entry.offset,
            digest: finished(&entry.digest),
        };
        match kind {
            EntryKind::Plain => entries.push(row),
            EntryKind::Sealed | EntryKind::Notebook | EntryKind::Runtime => {
                reseal(kind, &row.path, &entry.whole, &mut check)?;
                sink(Piece {
                    path: &row.path,
                    kind,
                    first: true,
                    last: true,
                    bytes: &entry.whole,
                })?;
                entries.push(row);
            }
            EntryKind::Memory => {
                memory_row = Some(row.digest);
                memory = Some(entry.whole);
            }
            EntryKind::Sidecar => {
                sidecars.push((row.path.clone(), entry.whole));
                sidecar_rows.push(row);
            }
        }
    };
    // Nothing may follow the manifest.
    if frames.input.read(&mut [0; 1])? != 0 {
        return Err(damaged());
    }
    if manifest.format != FORMAT || manifest.record.lifecycle.state != PersonalUiaState::Paused {
        return Err(denied(OTHER_VERSION));
    }
    if manifest.entries != entries
        || manifest.sidecars != sidecar_rows
        || manifest.memory.map(|row| row.digest) != memory_row
        || manifest.forgotten.len() > MAX_FORGOTTEN
        || entries.len() > MAX_ENTRIES
        || nested(&entries)
    {
        return Err(damaged());
    }
    if let (Some(row), Some(bytes)) = (manifest.memory, &memory)
        && personal_uia_memory::check_whole_memory(&manifest.record, bytes, key)? != row.revision
    {
        return Err(damaged());
    }
    Ok(Verified {
        digest: finished(&frames.digest),
        manifest,
        memory,
        sidecars,
    })
}

/// Whether one entry would have to be the directory of another.
fn nested(entries: &[EntryRow]) -> bool {
    let files: BTreeSet<_> = entries.iter().map(|row| row.path.as_str()).collect();
    entries.iter().any(|row| {
        row.path
            .match_indices('/')
            .any(|(end, _)| files.contains(&row.path[..end]))
    })
}

/// Identity and extent of a file without its content.
pub(super) type Stamp = (u64, u64, u64, i64, i64);

pub(super) fn stamp(file: &File) -> io::Result<Stamp> {
    let meta = file.metadata()?;
    Ok((
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

/// One entry of a directory outside the home that only the owner can change.
pub(super) struct Place {
    pub(super) directory: File,
    pub(super) parent: PathBuf,
    pub(super) name: String,
}

impl Place {
    /// A copy of the home must never contain its own backup or the key to it.
    pub(super) fn new(home: &Path, path: &Path) -> Result<Self, HostError> {
        let refused = || denied(PLACE);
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
        if parent.starts_with(home.canonicalize()?) {
            return Err(denied(INSIDE_HOME));
        }
        Ok(Self {
            directory,
            parent,
            name,
        })
    }

    pub(super) fn name(&self) -> &Path {
        Path::new(&self.name)
    }

    pub(super) fn require_free(&self) -> Result<(), HostError> {
        if entry_type_at(self.directory.as_fd(), self.name())?.is_some() {
            return Err(taken());
        }
        Ok(())
    }

    /// Open an existing backup.
    pub(super) fn open(&self) -> Result<File, HostError> {
        let file = open_beneath(self.directory.as_fd(), self.name(), OpenMode::read_only())
            .map_err(|_| denied(MISSING))?;
        if !file.metadata()?.is_file() {
            return Err(denied(MISSING));
        }
        Ok(file)
    }

    /// Load the recovery key that lies apart from this backup. The stamp names
    /// the key file in a review. Its content never leaves the custody.
    pub(super) fn recovery_key(
        &self,
        home: &Path,
        key_file: &Path,
    ) -> Result<(RecoveryKey, Stamp), HostError> {
        let place = Self::new(home, key_file)?;
        let (key, own) = (place.directory.metadata()?, self.directory.metadata()?);
        if (key.dev(), key.ino()) == (own.dev(), own.ino()) {
            return Err(denied(TOGETHER));
        }
        let loaded = RecoveryKey::load(&place.directory, place.name())?;
        let file = open_beneath(place.directory.as_fd(), place.name(), OpenMode::read_only())?;
        Ok((loaded, stamp(&file)?))
    }
}

pub(super) fn taken() -> HostError {
    denied(TAKEN)
}

#[cfg(test)]
pub(super) mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::super::{open_private, retirement::tests::paused_record};
    use super::*;
    use crate::personal_uia_memory::custody;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const TEXT: &[u8] = b"The heating is off in May.";

    /// A place for keys and one for backups, both outside every home.
    pub(in crate::personal_uia_lifecycle) struct Vault(tempfile::TempDir);

    impl Vault {
        pub(in crate::personal_uia_lifecycle) fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            for name in ["home", "keys", "backups", "instance"] {
                let path = root.path().join(name);
                fs::create_dir(&path)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            }
            let vault = Self(root);
            RecoveryKey::create(&open_private(&vault.path("keys"))?, Path::new("key"))?;
            Ok(vault)
        }

        pub(in crate::personal_uia_lifecycle) fn path(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        fn key(&self) -> TestResult<RecoveryKey> {
            Ok(RecoveryKey::load(
                &open_private(&self.path("keys"))?,
                Path::new("key"),
            )?)
        }
    }

    fn manifest(entries: Vec<EntryRow>) -> TestResult<Manifest> {
        Ok(Manifest {
            format: FORMAT.into(),
            created_at: Timestamp::UNIX_EPOCH,
            record: paused_record("assistant")?,
            epoch: NonZeroU64::MIN,
            entries,
            sidecars: Vec::new(),
            memory: None,
            grants: Vec::new(),
            grant_revision: None,
            open_work: None,
            forgotten: BTreeMap::new(),
            not_included: Vec::new(),
        })
    }

    /// Frame positions follow from the lengths before each block.
    fn split(bytes: &[u8]) -> TestResult<(&[u8], Vec<&[u8]>)> {
        let (head, mut rest) = bytes.split_at(MAGIC.len() + 32);
        let mut frames = Vec::new();
        while !rest.is_empty() {
            let mut end = 0;
            for _ in 0..2 {
                let length: [u8; 4] = rest[end..end + 4].try_into()?;
                end += 4 + usize::try_from(u32::from_be_bytes(length))?;
            }
            let (frame, next) = rest.split_at(end);
            frames.push(frame);
            rest = next;
        }
        Ok((head, frames))
    }

    fn join(head: &[u8], frames: &[&[u8]]) -> Vec<u8> {
        [&[head][..], frames].concat().concat()
    }

    fn write(key: &RecoveryKey, bodies: &[(&str, EntryKind, &[u8])]) -> TestResult<Vec<u8>> {
        let mut writer = Writer::new(Vec::new(), key)?;
        let mut rows = Vec::new();
        for (path, kind, body) in bodies {
            rows.push(writer.entry(path, *kind, &mut { *body }, body.len() as u64)?);
        }
        Ok(writer.finish(&manifest(rows)?)?.0)
    }

    fn read(key: &RecoveryKey, bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, HostError> {
        let mut found: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        verify(&mut { bytes }, key, &mut |piece| {
            assert_eq!(piece.first, !found.contains_key(piece.path));
            found
                .entry(piece.path.to_owned())
                .or_default()
                .extend_from_slice(piece.bytes);
            Ok(())
        })?;
        Ok(found)
    }

    #[test]
    fn a_backup_returns_the_same_bytes_and_shows_nothing_without_the_key() -> TestResult {
        let vault = Vault::new()?;
        let key = vault.key()?;
        let large = vec![7; CHUNK + 3];
        let bytes = write(
            &key,
            &[
                ("transcripts/session.jsonl", EntryKind::Plain, TEXT),
                ("transcripts/large.jsonl", EntryKind::Plain, &large),
                ("persona-empty.json", EntryKind::Plain, b""),
            ],
        )?;
        let found = read(&key, &bytes)?;
        assert_eq!(found["transcripts/session.jsonl"], TEXT);
        assert_eq!(found["transcripts/large.jsonl"], large);
        assert!(found["persona-empty.json"].is_empty());
        let seed = fs::read(vault.path("keys").join("key"))?;
        for secret in [TEXT, b"session.jsonl".as_slice(), &seed[seed.len() - 32..]] {
            assert!(!bytes.windows(secret.len()).any(|part| part == secret));
        }
        let other = Vault::new()?;
        assert!(read(&other.key()?, &bytes).is_err());
        Ok(())
    }

    #[test]
    fn a_truncated_reordered_spliced_or_longer_file_is_refused() -> TestResult {
        let vault = Vault::new()?;
        let key = vault.key()?;
        let bodies: [(&str, EntryKind, &[u8]); 2] = [
            ("jobs/a", EntryKind::Plain, b"one"),
            ("jobs/b", EntryKind::Plain, b"two"),
        ];
        let bytes = write(&key, &bodies)?;
        let twin = write(&key, &bodies)?;
        let (head, frames) = split(&bytes)?;
        let (_, foreign) = split(&twin)?;
        assert_eq!(frames.len(), 3);
        assert_eq!(join(head, &frames), bytes);
        read(&key, &bytes)?;
        for refused in [
            bytes[..bytes.len() - 1].to_vec(),
            join(head, &frames[..2]),
            join(head, &frames[1..]),
            join(head, &[frames[1], frames[0], frames[2]]),
            join(head, &[foreign[0], frames[1], frames[2]]),
            join(head, &[frames[0], frames[1], frames[2], frames[2]]),
            [&bytes[..], b"x"].concat(),
            Vec::new(),
        ] {
            assert!(read(&key, &refused).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_listed_relative_names_are_carried() -> TestResult {
        for path in [
            "",
            "/etc/passwd",
            "jobs",
            "jobs/../../x",
            "jobs/./x",
            "jobs//x",
            "jobs/x.lock",
            "transcripts/x.lease",
            "jobs/.x.tmp",
            "grants/grant-1.json",
            ".uia-key-outreach/kek",
            "memory-disclosures/x",
            "memory-spaces-1/state.v1",
            "assistant-policy-access-v1.sealed",
            "personal-reflection-v1.sealed",
            "wake-decisions-v1.sealed",
            "chat-attachments-v1/x",
            "catalog/x",
            "outreach-v1.sealed/x",
            "new-store.v2",
            "jobs/1/2/3/4/5/6/7/8",
            "project-parts",
            "project-parts/x",
            "transcripts/.isolated",
            "transcripts/.isolated/x/y.jsonl",
        ] {
            assert_eq!(entry_kind(path), None, "{path}");
        }
        assert_eq!(entry_kind(&format!("jobs/{}", "a".repeat(MAX_PATH))), None);
        assert_eq!(entry_kind("jobs/records/a.json"), Some(EntryKind::Plain));
        assert_eq!(
            entry_kind("notebook-runtime/jobs/records/a.json"),
            Some(EntryKind::Runtime)
        );
        assert_eq!(entry_kind("outreach-v1.sealed"), Some(EntryKind::Sealed));
        assert_eq!(classify("project-parts", false), Name::Projects);
        assert_eq!(classify("catalog", true), Name::Skipped);
        assert_eq!(classify("catalog", false), Name::Unknown);
        assert_eq!(
            classify("personal-reflection-v1.sealed", false),
            Name::LeftOut("look_back")
        );
        assert_eq!(
            classify("chat-attachments-v1", false),
            Name::LeftOut("chat_attachments")
        );

        let vault = Vault::new()?;
        let key = vault.key()?;
        assert!(write(&key, &[("grants/a", EntryKind::Plain, b"")]).is_err());
        let twice: [(&str, EntryKind, &[u8]); 2] = [
            ("jobs/a", EntryKind::Plain, b""),
            ("jobs/a", EntryKind::Plain, b""),
        ];
        assert!(read(&key, &write(&key, &twice)?).is_err());
        let inside: [(&str, EntryKind, &[u8]); 2] = [
            ("persona-a", EntryKind::Plain, b""),
            ("persona-a/b", EntryKind::Plain, b""),
        ];
        assert!(read(&key, &write(&key, &inside)?).is_err());
        let mut writer = Writer::new(io::sink(), &key)?;
        assert!(
            writer
                .entry("jobs/a", EntryKind::Plain, &mut io::empty(), MAX_ENTRY + 1)
                .is_err()
        );
        // A source that is shorter or longer than announced changed.
        assert!(
            writer
                .entry("jobs/a", EntryKind::Plain, &mut { TEXT }, 1)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn sealed_values_move_between_both_keys_and_keep_their_surroundings() -> TestResult {
        let vault = Vault::new()?;
        let key = vault.key()?;
        let instance = open_private(&vault.path("instance"))?;
        let sealed = custody::seal(&instance, RESULT_PURPOSE, b"job", TEXT)?;
        let text = format!(
            "{{ \"id\" : \"work-1\",\"result\":\"{}\", \"note\":\"plain\" }}",
            BASE64URL_NOPAD.encode(&sealed)
        );
        let carried = reseal(
            EntryKind::Runtime,
            "notebook-runtime/jobs/records/a.json",
            text.as_bytes(),
            &mut |purpose, value| custody::export(&instance, purpose, value, &key),
        )?;
        assert_ne!(carried, text.as_bytes());
        assert!(carried.starts_with(b"{ \"id\" : \"work-1\",\"result\":\""));
        let bytes = write(
            &key,
            &[("notebook-runtime/a.json", EntryKind::Runtime, &carried)],
        )?;
        read(&key, &bytes)?;
        // A value under the local key is not one that the owner can recover.
        let local = write(
            &key,
            &[(
                "notebook-runtime/a.json",
                EntryKind::Runtime,
                text.as_bytes(),
            )],
        )?;
        assert!(read(&key, &local).is_err());

        let other = Vault::new()?;
        let target = open_private(&other.path("instance"))?;
        let restored = reseal(EntryKind::Runtime, "x", &carried, &mut |purpose, value| {
            custody::import(&target, purpose, value, &key)
        })?;
        let value: Value = serde_json::from_slice(&restored)?;
        let sealed =
            BASE64URL_NOPAD.decode(value["result"].as_str().ok_or("result")?.as_bytes())?;
        assert_eq!(
            custody::open(&target, RESULT_PURPOSE, b"job", &sealed)?.as_slice(),
            TEXT
        );

        let notebook = custody::seal(&instance, NOTEBOOK.1, b"book", TEXT)?;
        let mut file = 5_u32.to_be_bytes().to_vec();
        file.extend_from_slice(b"route");
        file.extend_from_slice(&notebook);
        let moved = reseal(
            EntryKind::Notebook,
            NOTEBOOK.0,
            &file,
            &mut |purpose, value| custody::export(&instance, purpose, value, &key),
        )?;
        assert_eq!(moved[..9], file[..9]);
        assert!(
            reseal(
                EntryKind::Notebook,
                NOTEBOOK.0,
                &file[..6],
                &mut |_, value| Ok(value.clone())
            )
            .is_err()
        );
        // Another purpose than the one of the file is refused.
        assert!(
            reseal(
                EntryKind::Sealed,
                "outreach-v1.sealed",
                &notebook,
                &mut |purpose, value| { custody::export(&instance, purpose, value, &key) }
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn places_lie_outside_the_home_and_apart() -> TestResult {
        let vault = Vault::new()?;
        let home = vault.path("home");
        assert!(Place::new(&home, Path::new("backup")).is_err());
        assert!(Place::new(&home, &home.join("backup")).is_err());
        assert!(Place::new(&home, &vault.path("backups").join("../home/x")).is_err());
        assert!(Place::new(&home, &vault.path("missing").join("x")).is_err());
        let place = Place::new(&home, &vault.path("backups").join("one"))?;
        place.require_free()?;
        place.recovery_key(&home, &vault.path("keys").join("key"))?;
        let beside = Place::new(&home, &vault.path("keys").join("one"))?;
        assert!(
            beside
                .recovery_key(&home, &vault.path("keys").join("key"))
                .is_err()
        );
        fs::write(vault.path("backups").join("one"), b"")?;
        assert!(place.require_free().is_err());
        fs::set_permissions(vault.path("backups"), fs::Permissions::from_mode(0o777))?;
        assert!(Place::new(&home, &vault.path("backups").join("two")).is_err());
        Ok(())
    }
}
