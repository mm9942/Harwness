//! Whether a conversation, or one message of it, may be learned from and
//! remembered. The choice is outside the learning ledger, because a new
//! definition starts a fresh ledger and would silently remember the
//! conversation again.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, hash_map::Entry},
};

use harw_protocol::uia::AssistantInstanceKey;
use harw_runtime::personal_persona::claim::{ClaimSource, ClaimState};
use harw_session_host::uia_catalog::ThreadKey;
use harw_types::{SessionId, ThreadId};

use super::*;
use crate::{
    personal_uia_checkpoint::{erase, present},
    personal_uia_threads,
};

const FILE: &str = ".personal-conversation-memory.json";
const MAX_FILE_BYTES: usize = 128 * 1024;
const MAX_ROWS: usize = 256;
const MAX_MESSAGES: usize = 256;
const MAX_MESSAGE_ID_BYTES: usize = 256;
const VERSION: u8 = 1;

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Memory {
    version: u8,
    excluded: Vec<SessionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    messages: Vec<KeptOut>,
}

/// One verified view per pass. Recheck it at the end of traversal so an
/// exclusion on an earlier page invalidates the entire selection.
#[derive(PartialEq, Eq)]
pub(crate) struct ReviewPermissions(Memory);

impl ReviewPermissions {
    pub(crate) fn read(dir: &File) -> Result<Self, HostError> {
        load(dir).map(Self)
    }

    pub(crate) fn allows(&self, session: &SessionId) -> bool {
        !self.0.excluded.contains(session)
    }

    pub(crate) fn allows_message(
        &self,
        thread: Option<&AssistantThreadId>,
        message: &ItemId,
    ) -> bool {
        !self
            .0
            .messages
            .iter()
            .any(|entry| entry.is(thread, message))
    }
}

/// One message that never teaches anything. The same message ID can stand in
/// two conversations, so the conversation belongs to it.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeptOut {
    /// None is the main conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<AssistantThreadId>,
    message: ItemId,
}

impl KeptOut {
    /// Conversations of a project have their own rules and never stand here.
    fn valid(&self) -> bool {
        (1..=MAX_MESSAGE_ID_BYTES).contains(&self.message.as_str().len())
            && !self.thread.as_ref().is_some_and(in_project)
    }

    fn is(&self, thread: Option<&AssistantThreadId>, message: &ItemId) -> bool {
        self.thread.as_ref() == thread && self.message == *message
    }
}

pub(super) fn in_project(thread: &AssistantThreadId) -> bool {
    thread.project_part().is_some()
}

fn load(instance: &File) -> Result<Memory, HostError> {
    let Some(bytes) = store::read_private(instance, FILE, MAX_FILE_BYTES)? else {
        return Ok(Memory {
            version: VERSION,
            excluded: Vec::new(),
            messages: Vec::new(),
        });
    };
    let memory: Memory = serde_json::from_slice(&bytes).map_err(|_| HostError::Revoked)?;
    let repeated = memory
        .excluded
        .iter()
        .enumerate()
        .any(|(i, session)| memory.excluded[..i].contains(session))
        || memory
            .messages
            .iter()
            .enumerate()
            .any(|(i, row)| memory.messages[..i].contains(row));
    if memory.version != VERSION
        || memory.excluded.len() > MAX_ROWS
        || memory.messages.len() > MAX_MESSAGES
        || repeated
        || !memory.messages.iter().all(KeptOut::valid)
    {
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

/// The session of a conversation. An archived one still has its messages. A
/// conversation of a project and one that this instance does not list have none
/// here.
pub(crate) fn session_of(
    instance: &File,
    record: &PersonalUiaRecord,
    thread: Option<&AssistantThreadId>,
) -> Result<SessionId, HostError> {
    let Some(thread) = thread else {
        return Ok(record.canonical_session.clone());
    };
    if in_project(thread) {
        return Err(HostError::NotFound);
    }
    let thread = ThreadId::from_str(thread.as_str());
    personal_uia_threads::find(instance, &record.instance, &thread)?.ok_or(HostError::NotFound)?;
    Ok(ThreadKey::of(record, &thread)?.session())
}

/// Whether the owner did not keep this one message out. An unreadable list
/// means no.
pub(crate) fn may_learn_from(
    instance: &File,
    thread: Option<&AssistantThreadId>,
    message: &ItemId,
) -> bool {
    load(instance).is_ok_and(|memory| !memory.messages.iter().any(|row| row.is(thread, message)))
}

/// Ask this before anything learns from one message. Without the main
/// conversation nothing is learned anywhere. Anything unreadable means no.
pub(crate) fn may_teach(
    instance: &File,
    record: &PersonalUiaRecord,
    thread: Option<&AssistantThreadId>,
    message: &ItemId,
) -> bool {
    may_remember(instance, &record.canonical_session)
        && session_of(instance, record, thread)
            .is_ok_and(|session| may_remember(instance, &session))
        && may_learn_from(instance, thread, message)
}

/// Those of `among` that may not teach, each with its conversation. Unlike the
/// answer of [`may_teach`] this may remove what is stored, so anything
/// unreadable is an error and never counts as excluded.
pub(crate) fn kept_out<'a>(
    instance: &File,
    record: &PersonalUiaRecord,
    among: impl IntoIterator<Item = (Option<&'a AssistantThreadId>, &'a ItemId)>,
) -> Result<HashSet<(Option<AssistantThreadId>, ItemId)>, HostError> {
    let memory = load(instance)?;
    let main = memory.excluded.contains(&record.canonical_session);
    let mut closed: HashMap<&AssistantThreadId, bool> = HashMap::new();
    let mut found = HashSet::new();
    for (thread, message) in among {
        let conversation = match thread {
            None => false,
            Some(named) => match closed.entry(named) {
                Entry::Occupied(known) => *known.get(),
                Entry::Vacant(place) => {
                    let out = match session_of(instance, record, thread) {
                        Ok(session) => memory.excluded.contains(&session),
                        Err(HostError::NotFound) => true,
                        Err(error) => return Err(error),
                    };
                    *place.insert(out)
                }
            },
        };
        if main || conversation || memory.messages.iter().any(|row| row.is(thread, message)) {
            found.insert((thread.cloned(), message.clone()));
        }
    }
    Ok(found)
}

/// For a source that names its message but not the conversation. It counts as
/// kept out if it is so in any conversation, and also if the list cannot be read.
pub(super) fn kept_out_anywhere(instance: &File, message: &ItemId) -> bool {
    load(instance).map_or(true, |memory| {
        memory.messages.iter().any(|row| row.message == *message)
    })
}

/// The messages that a note cites.
pub(super) fn cited_messages(claim: &Claim) -> impl Iterator<Item = &ItemId> {
    claim.sources.iter().filter_map(|source| match source {
        ClaimSource::OwnerMessage { message, .. } => Some(message),
        _ => None,
    })
}

/// Keep one message out of learning for good. The other messages and
/// conversations stay as they are. Repeating it returns the same receipt.
///
/// Busy, Revoked, Denied and NotFound mean that nothing was written. After any
/// other error the write may have happened.
pub(crate) fn exclude_message(
    instance: &File,
    key: &AssistantInstanceKey,
    thread: Option<&AssistantThreadId>,
    message: &ItemId,
    authorized: &dyn Fn() -> bool,
) -> Result<ContentDigest, HostError> {
    let row = KeptOut {
        thread: thread.cloned(),
        message: message.clone(),
    };
    if !row.valid() {
        return Err(refused());
    }
    let receipt = digest(&(
        "harw.personal-uia.message-kept-out/v1",
        key,
        thread,
        message,
    ))?;
    let _lock = store::write_lock(instance).map_err(unwritten)?;
    let mut memory = load(instance).map_err(unwritten)?;
    if memory.messages.contains(&row) {
        return Ok(receipt);
    }
    // An older choice is never dropped for a new one.
    if memory.messages.len() >= MAX_MESSAGES {
        return Err(refused());
    }
    memory.messages.push(row);
    let bytes = serde_json::to_vec(&memory).map_err(|_| HostError::Revoked)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(refused());
    }
    if !authorized() {
        return Err(HostError::Revoked);
    }
    store::write_private(instance, FILE, &bytes).map_err(|error| match error {
        HostError::Storage(_) => error,
        _ => HostError::Storage("The exclusion of the message may not be stored.".into()),
    })?;
    Ok(receipt)
}

fn refused() -> HostError {
    HostError::Denied("This message cannot be excluded from learning.".into())
}

/// A failure before the write must not look like one of the write.
fn unwritten(error: HostError) -> HostError {
    match error {
        HostError::Busy(_) | HostError::Revoked | HostError::Denied(_) | HostError::NotFound => {
            error
        }
        _ => HostError::Revoked,
    }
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

/// One conversation of an assistant with its private directory.
pub(super) struct Conversation<'a> {
    pub(super) directory: &'a File,
    pub(super) path: &'a Path,
    pub(super) record: &'a PersonalUiaRecord,
    /// None is the main one. The session comes from [`session_of`].
    pub(super) thread: Option<&'a AssistantThreadId>,
    pub(super) session: &'a SessionId,
    pub(super) language: UiLanguage,
}

impl Conversation<'_> {
    /// Whether the change has something to do. An interrupted exclusion still
    /// has, so that repeating it completes the removal.
    pub(super) fn changes(&self, state: &State, remember: bool) -> Result<bool, HostError> {
        let remembered =
            remembered(self.directory, self.session).map_err(|_| self.unavailable())?;
        if remember || remembered {
            return Ok(remembered != remember);
        }
        Ok(match self.thread {
            None => {
                !state.pending.is_empty()
                    || !state.incomplete.is_empty()
                    || present(self.directory)?
            }
            // The stored summaries belong to all conversations and the open
            // gaps to a setting, so neither says anything about this one.
            Some(thread) => {
                state
                    .pending
                    .iter()
                    .any(|row| row.thread.as_ref() == Some(thread))
                    || Target::holds_conversation_turns(self.directory, self.record, thread)?
            }
        })
    }

    /// Drop what still waits from this named conversation. The other ones, the
    /// gaps and the notes the owner reviewed stay. A proposed or automatic note
    /// names only its message, so the transcript decides. If that cannot be
    /// read, every such note from a conversation goes.
    pub(super) fn discard(
        &self,
        thread: &AssistantThreadId,
        state: &mut State,
    ) -> Result<(), HostError> {
        state
            .pending
            .retain(|row| row.thread.as_ref() != Some(thread));
        let proposed: Vec<(ContentDigest, Vec<ItemId>)> = state
            .claims()
            .iter()
            .filter(|(id, claim)| {
                (claim.state == ClaimState::Proposed || state.is_automatic(id))
                    && claim.from_conversation()
            })
            .map(|(id, claim)| (*id, cited_messages(claim).cloned().collect()))
            .collect();
        let wanted: HashSet<ItemId> = proposed
            .iter()
            .flat_map(|(_, messages)| messages.iter().cloned())
            .collect();
        let found = match episodes::read_pairs(self.directory, self.path, self.session, &wanted) {
            Ok(turns) => Some(
                turns
                    .into_iter()
                    .map(|turn| turn.user)
                    .collect::<HashSet<_>>(),
            ),
            Err(error @ HostError::Busy(_)) => return Err(error),
            Err(_) => None,
        };
        for (id, messages) in proposed {
            let here = found
                .as_ref()
                .is_none_or(|found| messages.iter().any(|message| found.contains(message)));
            if here {
                state.remove_claim(id);
            }
        }
        Ok(())
    }

    /// Store the choice, the removal of the summary and the new generation
    /// under one lock. A learning commit prepared before then no longer fits
    /// the generation. A failed exclusion can already have stored the choice,
    /// so the conversation stays excluded.
    ///
    /// For a named conversation its marked turns go instead of the summary,
    /// which the next save removes.
    pub(super) fn commit(
        &self,
        remember: bool,
        snapshot: &Snapshot,
        state: State,
        receipt: ContentDigest,
        live: &dyn Fn() -> bool,
    ) -> Result<Snapshot, HostError> {
        let session = self.session;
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
                        return Ok(());
                    }
                    let removed = match self.thread {
                        None => erase(self.directory),
                        Some(thread) => {
                            Target::forget_conversation_turns(self.directory, self.record, thread)
                        }
                    };
                    removed.map_err(|_| self.unfinished())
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
    use harw_protocol::project_memory::PartId;

    use super::super::super::store::tests::{fixture, private_fixture_dir};
    use super::*;
    use crate::{personal_uia_provision::open_private, personal_uia_threads::store_test_threads};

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
            r#"{"version":1,"excluded":[],"messages":[{"message":""}]}"#,
            r#"{"version":1,"excluded":[],"messages":[{"message":"a"},{"message":"a"}]}"#,
            r#"{"version":1,"excluded":[],"messages":[{"message":"a","more":1}]}"#,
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
            messages: Vec::new(),
        })?;
        store::write_private(&instance, FILE, &full)?;
        assert!(set_held(&instance, &session, false).is_err());
        assert_eq!(std::fs::read(folder.path().join(FILE))?, full);
        Ok(())
    }

    #[test]
    fn one_message_is_kept_out_of_one_conversation_for_good()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = private_fixture_dir()?;
        let (record, dir) = (&fixture()?, &open_private(folder.path())?);
        let named = store_test_threads(dir, &record.instance, &[("one", false), ("two", true)])?;
        let one = AssistantThreadId::parse(named[0].as_str())?;
        let two = AssistantThreadId::parse(named[1].as_str())?;
        let (message, other) = (ItemId::from_str("message"), ItemId::from_str("other"));
        let exclude = |thread, message: &ItemId, authorized: bool| {
            exclude_message(dir, &record.instance, thread, message, &|| authorized)
        };

        assert!(matches!(
            exclude(Some(&one), &message, false),
            Err(HostError::Revoked)
        ));
        assert!(may_teach(dir, record, Some(&one), &message));
        let receipt = exclude(Some(&one), &message, true)?;
        let stored = store::read_private(dir, FILE, MAX_FILE_BYTES)?;
        assert_eq!(exclude(Some(&one), &message, false)?, receipt);
        assert_eq!(store::read_private(dir, FILE, MAX_FILE_BYTES)?, stored);
        assert!(!may_teach(dir, record, Some(&one), &message));
        assert!(may_teach(dir, record, Some(&one), &other));
        // The same ID in another conversation is another message.
        assert!(may_teach(dir, record, None, &message));
        assert!(may_teach(dir, record, Some(&two), &message));
        assert!(kept_out_anywhere(dir, &message));
        assert!(!kept_out_anywhere(dir, &other));

        // The switch of a conversation keeps the messages.
        let session = session_of(dir, record, Some(&two))?;
        set_held(dir, &session, false)?;
        assert!(!may_teach(dir, record, Some(&two), &message));
        assert!(may_teach(dir, record, None, &message));
        set_held(dir, &session, true)?;
        assert!(!may_learn_from(dir, Some(&one), &message));
        let among = [
            (Some(&one), &message),
            (Some(&two), &message),
            (None, &message),
        ];
        let out = kept_out(dir, record, among)?;
        assert_eq!(out, HashSet::from([(Some(one.clone()), message.clone())]));
        let unlisted = AssistantThreadId::parse("unlisted")?;
        assert_eq!(kept_out(dir, record, [(Some(&unlisted), &other)])?.len(), 1);
        // Without the main conversation nothing teaches.
        set_held(dir, &record.canonical_session, false)?;
        assert!(!may_teach(dir, record, Some(&two), &message));
        assert_ne!(exclude(None, &message, true)?, receipt);
        assert_eq!(load(dir)?.messages.len(), 2);
        Ok(())
    }

    #[test]
    fn only_a_listed_conversation_outside_projects_has_a_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = private_fixture_dir()?;
        let (record, dir) = (&fixture()?, &open_private(folder.path())?);
        let message = ItemId::from_str("message");
        assert_eq!(session_of(dir, record, None)?, record.canonical_session);
        let project = AssistantThreadId::for_project(&PartId::parse(&"a".repeat(64))?);
        for thread in [AssistantThreadId::parse("unlisted")?, project.clone()] {
            assert!(matches!(
                session_of(dir, record, Some(&thread)),
                Err(HostError::NotFound)
            ));
            assert!(!may_teach(dir, record, Some(&thread), &message));
        }
        assert!(matches!(
            exclude_message(dir, &record.instance, Some(&project), &message, &|| true),
            Err(HostError::Denied(_))
        ));
        assert!(store::read_private(dir, FILE, MAX_FILE_BYTES)?.is_none());
        Ok(())
    }

    #[test]
    fn a_full_or_unreadable_list_of_messages_is_refused_before_any_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = private_fixture_dir()?;
        let (record, dir) = (&fixture()?, &open_private(folder.path())?);
        let message = ItemId::from_str("message");
        let exclude =
            |message: &ItemId| exclude_message(dir, &record.instance, None, message, &|| true);
        // A file from before keeps its bytes without an excluded message.
        let older = br#"{"version":1,"excluded":["a"]}"#;
        store::write_private(dir, FILE, older)?;
        assert_eq!(serde_json::to_vec(&load(dir)?)?, older);

        let row = |row: usize| KeptOut {
            thread: None,
            message: ItemId::from_str(format!("row-{row}")),
        };
        let full = serde_json::to_vec(&Memory {
            version: VERSION,
            excluded: Vec::new(),
            messages: (0..MAX_MESSAGES).map(row).collect(),
        })?;
        store::write_private(dir, FILE, &full)?;
        assert!(matches!(exclude(&message), Err(HostError::Denied(_))));
        exclude(&ItemId::from_str("row-7"))?;
        assert_eq!(
            store::read_private(dir, FILE, MAX_FILE_BYTES)?.as_deref(),
            Some(&full[..])
        );

        store::write_private(dir, FILE, b"{")?;
        assert!(matches!(exclude(&message), Err(HostError::Revoked)));
        assert!(!may_learn_from(dir, None, &message));
        // Unknown is not excluded where something would be removed.
        assert!(kept_out(dir, record, [(None, &message)]).is_err());
        assert!(kept_out_anywhere(dir, &message));
        // Too large to be read is a storage error, but still before the write.
        store::write_private(dir, FILE, &vec![b' '; MAX_FILE_BYTES + 1])?;
        assert!(matches!(exclude(&message), Err(HostError::Revoked)));
        Ok(())
    }
}
