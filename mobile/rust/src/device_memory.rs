//! Memories that stay on this phone and can be added to one local chat message.
//!
//! Every record is sealed at rest; the key exists only in the platform
//! keystore. A chat gets a memory only after the user picked it for exactly
//! one message, and an API model only after the user approved exactly that
//! model and destination. Nothing here is captured, synchronised, offered to a
//! listener or callable by a model. A copy leaves for a server or arrives from
//! one only through the owner's reviewed transfer of exactly one memory. A
//! message can also use one server memory that the host released for exactly
//! its model; that text is never stored here.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{home::AppHome, secrets::PlatformKeystore};

mod hosted;
mod store;
pub(crate) mod turn;

#[cfg(feature = "onion")]
pub(crate) use hosted::HostedFact;
pub use hosted::HostedFactTicket;
use store::Store;

const MAX_SEARCH_BYTES: usize = 256;

/// Where a memory may be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum MobileDeviceMemorySpace {
    /// On-device models and API models the user approved.
    Personal,
    /// Models on this phone only, whatever was approved.
    Offline,
}

impl MobileDeviceMemorySpace {
    pub(crate) const ALL: [Self; 2] = [Self::Personal, Self::Offline];

    /// Stable directory and binding name.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Offline => "offline",
        }
    }
}

/// The server entry a memory was copied from. No `Debug`: it holds names.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct MobileDeviceMemoryOrigin {
    pub space: String,
    pub fact: String,
    pub revision: u64,
}

/// One stored memory. No `Debug`: it holds the text.
#[derive(Clone, uniffi::Record)]
pub struct MobileDeviceMemoryRow {
    pub space: MobileDeviceMemorySpace,
    pub id: String,
    pub revision: u64,
    pub updated_at_ms: i64,
    /// Shortened first line of the text; never stored on its own.
    pub name: String,
    pub text: String,
    /// Set while the text is still the unchanged copy of a server entry.
    #[uniffi(default = None)]
    pub origin: Option<MobileDeviceMemoryOrigin>,
}

/// Exactly one revision of one memory.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceMemorySelector {
    pub space: MobileDeviceMemorySpace,
    pub id: String,
    pub revision: u64,
}

/// Where the next message of a chat would be processed.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceMemoryDestination {
    pub on_device: bool,
    /// Empty on this phone.
    pub provider: String,
    pub model: String,
    /// `scheme://host[:port]`; empty on this phone.
    pub origin: String,
    /// Opaque binding of the exact model and destination.
    pub destination: String,
    /// Always true on this phone.
    pub approved: bool,
}

/// An API model that may receive picked memories until this is revoked.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceMemoryApproval {
    pub destination: String,
    pub provider: String,
    pub model: String,
    pub origin: String,
    pub approved_at_ms: i64,
}

/// The server entry that one message used. No `Debug`: it holds names.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceMemorySource {
    pub assistant: String,
    pub space: String,
    pub fact: String,
    pub updated: String,
}

/// A memory used by one message. No `Debug`: the name is part of its text.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceMemoryUse {
    pub name: String,
    pub revision: u64,
    /// Set for a memory that the server released for this message.
    #[uniffi(default = None)]
    pub source: Option<MobileDeviceMemorySource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceMemoryTurnState {
    /// Picked, but no model call has received the texts yet.
    Waiting,
    /// Handed to the model of the message.
    Sent,
    /// The destination had changed; the texts were not handed over.
    Refused,
    /// The server memory is gone. The message goes no further without it.
    SourceUnavailable,
}

/// The memories of the last message that used any.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceMemoryTurn {
    pub records: Vec<MobileDeviceMemoryUse>,
    pub state: MobileDeviceMemoryTurnState,
}

/// Fixed sentences: no paths, no names, no text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MobileDeviceMemoryError {
    #[error("the memories on this phone cannot be unlocked")]
    Locked,
    #[error("the memory was changed in the meantime")]
    Conflict,
    #[error("the memory does not exist any more")]
    NotFound,
    #[error("no more entries can be stored")]
    Full,
    #[error("the memories may not be sent to this destination")]
    DestinationDenied,
    #[error("invalid memory request")]
    Invalid,
    #[error("the memory storage could not be read or written")]
    Storage,
    #[error("the reviewed entry is no longer current")]
    NotReviewed,
    #[error("the server memory is not available")]
    SourceUnavailable,
}

type MemoryResult<T> = Result<T, MobileDeviceMemoryError>;

/// Memories of the app home below one files directory.
#[derive(uniffi::Object)]
pub struct DeviceMemoryStore {
    home: AppHome,
    keystore: Arc<dyn PlatformKeystore>,
}

impl DeviceMemoryStore {
    fn store(&self) -> Store<'_> {
        Store::open(&self.home, self.keystore.as_ref())
    }

    fn session_destination(&self, session_id: &str) -> MemoryResult<turn::Resolved> {
        let selection = turn::session_selection(&self.home, session_id)?;
        turn::destination(&self.home, selection.as_ref())
    }

    /// The destination of the session, if it is still the one the owner saw.
    fn shown_destination(
        &self,
        session_id: &str,
        approved_destination: &str,
    ) -> MemoryResult<turn::Resolved> {
        let resolved = self.session_destination(session_id)?;
        if resolved.digest != approved_destination {
            return Err(MobileDeviceMemoryError::DestinationDenied);
        }
        Ok(resolved)
    }

    /// The processor that a server memory is released for. It has to be allowed
    /// for this chat before the host is asked for the text.
    #[cfg(any(test, feature = "onion"))]
    pub(crate) fn release_target(
        &self,
        session_id: &str,
        approved_destination: &str,
    ) -> MemoryResult<turn::Resolved> {
        let resolved = self.shown_destination(session_id, approved_destination)?;
        let allowed = crate::uia::chat_uses_memory(&self.home, session_id)
            .map_err(|_| MobileDeviceMemoryError::Storage)?
            && (resolved.on_device || self.store().approved(&resolved.digest)?);
        if !allowed {
            return Err(MobileDeviceMemoryError::DestinationDenied);
        }
        Ok(resolved)
    }

    /// Adds the stored approval, which is the only thing that can grant one.
    fn shown(&self, resolved: turn::Resolved) -> MemoryResult<MobileDeviceMemoryDestination> {
        let approved = resolved.on_device || self.store().approved(&resolved.digest)?;
        Ok(resolved.into_shown(approved))
    }

    /// Stores the text of a reviewed server entry as a new memory. Repeating a
    /// call with its `mutation_id` finds the first copy.
    #[cfg(any(test, feature = "onion"))]
    pub(crate) fn keep_copy(
        &self,
        space: MobileDeviceMemorySpace,
        text: &str,
        origin: MobileDeviceMemoryOrigin,
        mutation_id: &str,
    ) -> MemoryResult<MobileDeviceMemoryRow> {
        self.store().create(space, text, mutation_id, Some(origin))
    }
}

/// All calls block; call them off the main thread.
#[uniffi::export]
impl DeviceMemoryStore {
    /// Opens the app home below `files_dir`. Creates neither a key nor a record.
    #[uniffi::constructor]
    pub fn new(
        files_dir: String,
        keystore: Arc<dyn PlatformKeystore>,
    ) -> Result<Arc<Self>, MobileDeviceMemoryError> {
        let home =
            AppHome::open(Path::new(&files_dir)).map_err(|_| MobileDeviceMemoryError::Storage)?;
        Ok(Arc::new(Self { home, keystore }))
    }

    /// Newest first. One unreadable record locks the whole list.
    pub fn list(
        &self,
        space: MobileDeviceMemorySpace,
    ) -> Result<Vec<MobileDeviceMemoryRow>, MobileDeviceMemoryError> {
        let mut rows = self.store().rows(space)?;
        newest_first(&mut rows);
        Ok(rows)
    }

    pub fn get(
        &self,
        space: MobileDeviceMemorySpace,
        id: String,
    ) -> Result<MobileDeviceMemoryRow, MobileDeviceMemoryError> {
        self.store().get(space, &id)
    }

    /// Records of both spaces that contain every word of `query`; a blank
    /// query finds everything.
    pub fn search(
        &self,
        query: String,
    ) -> Result<Vec<MobileDeviceMemoryRow>, MobileDeviceMemoryError> {
        if query.len() > MAX_SEARCH_BYTES {
            return Err(MobileDeviceMemoryError::Invalid);
        }
        let query = query.to_lowercase();
        let mut rows = Vec::new();
        {
            let store = self.store();
            for space in MobileDeviceMemorySpace::ALL {
                rows.extend(store.rows(space)?);
            }
        }
        rows.retain(|row| {
            let text = row.text.to_lowercase();
            query.split_whitespace().all(|term| text.contains(term))
        });
        newest_first(&mut rows);
        Ok(rows)
    }

    /// Creates a record (`id` missing, `expected` 0) or replaces exactly
    /// revision `expected`. Repeating a call with its `mutation_id` is safe.
    pub fn save(
        &self,
        space: MobileDeviceMemorySpace,
        id: Option<String>,
        expected: u64,
        text: String,
        mutation_id: String,
    ) -> Result<MobileDeviceMemoryRow, MobileDeviceMemoryError> {
        let text = zeroize::Zeroizing::new(text);
        match id {
            Some(id) => self
                .store()
                .update(space, &id, expected, &text, &mutation_id),
            None if expected == 0 => self.store().create(space, &text, &mutation_id, None),
            None => Err(MobileDeviceMemoryError::Invalid),
        }
    }

    /// Replaces exactly revision `expected` by a tombstone without text.
    pub fn forget(
        &self,
        space: MobileDeviceMemorySpace,
        id: String,
        expected: u64,
        mutation_id: String,
    ) -> Result<(), MobileDeviceMemoryError> {
        self.store().forget(space, &id, expected, &mutation_id)
    }

    /// Exactly the revision the owner chose to copy to a server. An offline
    /// memory is never a source.
    pub fn transfer_source(
        &self,
        selector: MobileDeviceMemorySelector,
    ) -> Result<MobileDeviceMemoryRow, MobileDeviceMemoryError> {
        if selector.space != MobileDeviceMemorySpace::Personal {
            return Err(MobileDeviceMemoryError::DestinationDenied);
        }
        let row = self.store().get(selector.space, &selector.id)?;
        if row.revision != selector.revision {
            return Err(MobileDeviceMemoryError::Conflict);
        }
        Ok(row)
    }

    /// Where the next message of an existing local chat goes.
    pub fn destination_for_session(
        &self,
        session_id: String,
    ) -> Result<MobileDeviceMemoryDestination, MobileDeviceMemoryError> {
        self.shown(self.session_destination(&session_id)?)
    }

    /// Where the first message of an unsent local chat would go.
    pub fn destination_for_new_chat(
        &self,
        selection: Option<String>,
        uia_id: Option<String>,
    ) -> Result<MobileDeviceMemoryDestination, MobileDeviceMemoryError> {
        let selection = turn::new_chat_selection(&self.home, selection, uia_id.as_deref())?;
        self.shown(turn::destination(&self.home, selection.as_ref())?)
    }

    /// Stores the owner's approval of the destination they were shown. It
    /// holds for every chat until it is revoked.
    pub fn approve_destination(
        &self,
        session_id: String,
        destination: String,
    ) -> Result<MobileDeviceMemoryDestination, MobileDeviceMemoryError> {
        let resolved = self.session_destination(&session_id)?;
        if resolved.digest != destination {
            return Err(MobileDeviceMemoryError::DestinationDenied);
        }
        if !resolved.on_device {
            self.store().approve(&resolved)?;
        }
        Ok(resolved.into_shown(true))
    }

    /// Newest first.
    pub fn approvals(&self) -> Result<Vec<MobileDeviceMemoryApproval>, MobileDeviceMemoryError> {
        self.store().approvals()
    }

    /// Ends an approval; a missing one is fine.
    pub fn revoke_destination(&self, destination: String) -> Result<(), MobileDeviceMemoryError> {
        self.store().revoke(&destination)
    }

    /// Arms the picked revisions for the next message `message` of the chat.
    /// All of them pass or nothing is armed.
    pub fn select_for_turn(
        &self,
        session_id: String,
        message: String,
        selectors: Vec<MobileDeviceMemorySelector>,
        approved_destination: String,
    ) -> Result<MobileDeviceMemoryTurn, MobileDeviceMemoryError> {
        if message.trim().is_empty() {
            return Err(MobileDeviceMemoryError::Invalid);
        }
        let resolved = self.session_destination(&session_id)?;
        if resolved.digest != approved_destination {
            return Err(MobileDeviceMemoryError::DestinationDenied);
        }
        // Held until the slot is armed, so a revocation or a forget cannot
        // slip between the check and the slot.
        let store = self.store();
        turn::select(&store, &session_id, &message, &selectors, &resolved, None)
    }

    /// The same together with the one released server memory of `ticket`. The
    /// ticket is spent, whatever comes after that.
    pub fn select_with_hosted(
        &self,
        session_id: String,
        message: String,
        selectors: Vec<MobileDeviceMemorySelector>,
        ticket: Arc<HostedFactTicket>,
        approved_destination: String,
    ) -> Result<MobileDeviceMemoryTurn, MobileDeviceMemoryError> {
        if message.trim().is_empty() {
            return Err(MobileDeviceMemoryError::Invalid);
        }
        let resolved = self.shown_destination(&session_id, &approved_destination)?;
        // Before the store lock: this also asks the other connection.
        let fact = ticket
            .take()
            .filter(|fact| fact.usable(&resolved.digest))
            .ok_or(MobileDeviceMemoryError::SourceUnavailable)?;
        let store = self.store();
        turn::select(
            &store,
            &session_id,
            &message,
            &selectors,
            &resolved,
            Some(fact),
        )
    }

    /// Drops picked memories that no message has used. Memory only.
    pub fn clear_turn(&self, session_id: String) {
        turn::release(&session_id);
    }

    /// Names and revisions of the last message that used memories.
    pub fn turn_use(&self, session_id: String) -> Option<MobileDeviceMemoryTurn> {
        turn::last_use(&session_id)
    }
}

fn newest_first(rows: &mut [MobileDeviceMemoryRow]) {
    rows.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Hashes fields with their lengths, so moving a boundary changes the digest.
fn hash_fields(mut hasher: blake3::Hasher, fields: &[&[u8]]) -> blake3::Hash {
    for field in fields {
        hasher.update(&(field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    hasher.finalize()
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    use super::*;
    use crate::secrets::test_support::MemoryKeystore;

    pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    pub(crate) struct Fixture {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) keystore: Arc<MemoryKeystore>,
        pub(crate) memory: Arc<DeviceMemoryStore>,
    }

    impl Fixture {
        pub(crate) fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let keystore = MemoryKeystore::new();
            let memory = Self::reopen(&dir, &keystore)?;
            Ok(Self {
                dir,
                keystore,
                memory,
            })
        }

        pub(crate) fn reopen(
            dir: &tempfile::TempDir,
            keystore: &Arc<MemoryKeystore>,
        ) -> TestResult<Arc<DeviceMemoryStore>> {
            Ok(DeviceMemoryStore::new(
                dir.path().to_string_lossy().into_owned(),
                keystore.clone(),
            )?)
        }

        pub(crate) fn home(&self) -> &AppHome {
            &self.memory.home
        }

        pub(crate) fn data(&self) -> PathBuf {
            self.home().device_memory_dir()
        }

        pub(crate) fn add(
            &self,
            space: MobileDeviceMemorySpace,
            text: &str,
        ) -> TestResult<MobileDeviceMemoryRow> {
            let mutation = harw_types::SessionId::new().as_str().to_owned();
            Ok(self.memory.save(space, None, 0, text.into(), mutation)?)
        }
    }

    pub(crate) fn pick(row: &MobileDeviceMemoryRow) -> MobileDeviceMemorySelector {
        MobileDeviceMemorySelector {
            space: row.space,
            id: row.id.clone(),
            revision: row.revision,
        }
    }

    /// Every regular file below `root`.
    pub(crate) fn files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut open = vec![root.to_path_buf()];
        while let Some(dir) = open.pop() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    open.push(entry.path());
                } else if kind.is_file() {
                    found.push(entry.path());
                }
            }
        }
        Ok(found)
    }

    pub(crate) fn contains(bytes: &[u8], needle: &str) -> bool {
        bytes
            .windows(needle.len())
            .any(|part| part == needle.as_bytes())
    }
}
