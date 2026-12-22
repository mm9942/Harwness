//! Whether a conversation may be learned from and remembered. The choice is
//! outside the learning ledger, because a new definition starts a fresh ledger
//! and would silently remember the conversation again.

use std::cell::{Cell, RefCell};

use harw_types::SessionId;

use super::*;
use crate::personal_uia_checkpoint::{erase, present};

const FILE: &str = ".personal-conversation-memory.json";
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_ROWS: usize = 256;
const VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Memory {
    version: u8,
    excluded: Vec<SessionId>,
}

fn load(instance: &File) -> Result<Memory, HostError> {
    let Some(bytes) = store::read_private(instance, FILE, MAX_FILE_BYTES)? else {
        return Ok(Memory {
            version: VERSION,
            excluded: Vec::new(),
        });
    };
    let memory: Memory = serde_json::from_slice(&bytes).map_err(|_| HostError::Revoked)?;
    let repeated = memory
        .excluded
        .iter()
        .enumerate()
        .any(|(i, session)| memory.excluded[..i].contains(session));
    if memory.version != VERSION || memory.excluded.len() > MAX_ROWS || repeated {
        return Err(HostError::Revoked);
    }
    Ok(memory)
}

/// The stored choice. A missing file excludes nothing, an unreadable one is an
/// error and never a yes.
pub(super) fn remembered(instance: &File, session: &SessionId) -> Result<bool, HostError> {
    Ok(!load(instance)?.excluded.contains(session))
}

/// Ask this before anything learns from a conversation, summarises it or keeps
/// a fact of it. An unreadable choice means no.
pub(crate) fn may_remember(instance: &File, session: &SessionId) -> bool {
    remembered(instance, session).unwrap_or(false)
}

/// Refuse a reviewed local step for an excluded conversation.
pub(crate) fn require_remembered(
    home: &Path,
    instance: &File,
    session: &SessionId,
) -> Result<(), HostError> {
    if may_remember(instance, session) {
        return Ok(());
    }
    Err(HostError::Denied(
        tr_for(
            language(home),
            "personal.conversation_not_remembered",
            "This conversation is excluded from learning and memory.",
        )
        .into(),
    ))
}

/// The caller holds the persona lock. An unreadable or full file is refused
/// and never replaced.
pub(super) fn set_held(
    instance: &File,
    session: &SessionId,
    remember: bool,
) -> Result<(), HostError> {
    let mut memory = load(instance)?;
    if memory.excluded.contains(session) != remember {
        return Ok(());
    }
    if remember {
        memory.excluded.retain(|excluded| excluded != session);
    } else {
        memory.excluded.push(session.clone());
    }
    let bytes = serde_json::to_vec(&memory).map_err(|_| HostError::Revoked)?;
    if memory.excluded.len() > MAX_ROWS || bytes.len() > MAX_FILE_BYTES {
        return Err(HostError::Revoked);
    }
    store::write_private(instance, FILE, &bytes)
}

/// The canonical conversation of one assistant with its private directory.
pub(super) struct Conversation<'a> {
    pub(super) directory: &'a File,
    pub(super) path: &'a Path,
    pub(super) record: &'a PersonalUiaRecord,
    pub(super) language: UiLanguage,
}

impl Conversation<'_> {
    /// Whether the change has something to do. An interrupted exclusion still
    /// has, so that repeating it completes the removal.
    pub(super) fn changes(&self, state: &State, remember: bool) -> Result<bool, HostError> {
        let remembered = remembered(self.directory, &self.record.canonical_session)
            .map_err(|_| self.unavailable())?;
        Ok(if remember {
            !remembered
        } else {
            remembered
                || !state.pending.is_empty()
                || !state.incomplete.is_empty()
                || present(self.directory)?
        })
    }

    /// Store the choice, the removal of the summary and the new generation
    /// under one lock. A learning commit prepared before then no longer fits
    /// the generation. A failed exclusion can already have stored the choice,
    /// so the conversation stays excluded.
    pub(super) fn commit(
        &self,
        remember: bool,
        snapshot: &Snapshot,
        state: State,
        receipt: ContentDigest,
        live: &dyn Fn() -> bool,
    ) -> Result<Snapshot, HostError> {
        let session = &self.record.canonical_session;
        let failure = RefCell::new(None);
        let included = Cell::new(false);
        // This only touches the files of the switch and the summary, never the
        // journal entry that is being published.
        let switch = || {
            if !live() {
                return false;
            }
            // A failed write can still have replaced the file.
            included.set(remember);
            let stored = set_held(self.directory, session, remember)
                .map_err(|_| self.unavailable())
                .and_then(|()| {
                    if remember {
                        Ok(())
                    } else {
                        erase(self.directory).map_err(|_| self.unfinished())
                    }
                });
            match stored {
                Ok(()) => true,
                Err(error) => {
                    *failure.borrow_mut() = Some(error);
                    false
                }
            }
        };
        let result = store::commit_learning_guarded(
            self.directory,
            self.path,
            self.record,
            snapshot,
            state,
            snapshot.fields.clone(),
            receipt,
            &switch,
        );
        result.map_err(|error| {
            // Without its commit the conversation must not be remembered again.
            if included.get()
                && let Ok(_lock) = store::write_lock(self.directory)
            {
                let _ = set_held(self.directory, session, false);
            }
            failure.take().unwrap_or(error)
        })
    }

    fn unavailable(&self) -> HostError {
        HostError::Storage(
            tr_for(
                self.language,
                "personal.conversation_memory_unreadable",
                "The memory setting of this conversation cannot be read or saved.",
            )
            .into(),
        )
    }

    fn unfinished(&self) -> HostError {
        HostError::Busy(
            tr_for(
                self.language,
                "personal.conversation_summary_kept",
                "The conversation is excluded, but its stored summary could not be removed yet. Repeat the command.",
            )
            .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::store::tests::private_fixture_dir;
    use super::*;
    use crate::personal_uia_provision::open_private;

    #[test]
    fn a_conversation_is_remembered_until_its_owner_excludes_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let session = SessionId::try_from_str("first")?;
        let other = SessionId::try_from_str("second")?;
        assert!(may_remember(&instance, &session));
        set_held(&instance, &session, true)?;
        assert!(!folder.path().join(FILE).exists());

        set_held(&instance, &session, false)?;
        set_held(&instance, &session, false)?;
        assert!(!may_remember(&instance, &session));
        assert!(may_remember(&instance, &other));
        assert_eq!(load(&instance)?.excluded.len(), 1);
        assert!(matches!(
            require_remembered(folder.path(), &instance, &session),
            Err(HostError::Denied(_))
        ));

        set_held(&instance, &session, true)?;
        assert!(remembered(&instance, &session)?);
        require_remembered(folder.path(), &instance, &session)?;
        Ok(())
    }

    #[test]
    fn a_damaged_or_full_file_remembers_nothing_and_is_kept()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let session = SessionId::try_from_str("first")?;
        for damaged in [
            "{",
            r#"{"version":2,"excluded":[]}"#,
            r#"{"version":1,"excluded":["a","a"]}"#,
            r#"{"version":1,"excluded":[],"more":1}"#,
        ] {
            store::write_private(&instance, FILE, damaged.as_bytes())?;
            assert!(remembered(&instance, &session).is_err());
            assert!(!may_remember(&instance, &session));
            for remember in [true, false] {
                assert!(set_held(&instance, &session, remember).is_err());
            }
            assert_eq!(std::fs::read_to_string(folder.path().join(FILE))?, damaged);
        }
        let excluded = (0..MAX_ROWS)
            .map(|row| SessionId::try_from_str(format!("row-{row}")))
            .collect::<Result<Vec<_>, _>>()?;
        let full = serde_json::to_vec(&Memory {
            version: VERSION,
            excluded,
        })?;
        store::write_private(&instance, FILE, &full)?;
        assert!(set_held(&instance, &session, false).is_err());
        assert_eq!(std::fs::read(folder.path().join(FILE))?, full);
        Ok(())
    }
}
