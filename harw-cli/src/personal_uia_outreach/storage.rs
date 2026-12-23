//! Independently sealed, instance-local files. A reminder must still work when
//! conversational initiative is off or its policy is unavailable. Besides these
//! two journals, the summary of a long conversation uses the same sealed form.

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::SessionId;
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use super::{
    inbox::Reminders,
    policy::{Outbox, State},
};
use crate::{
    personal_uia_checkpoint::ConversationCheckpoint, personal_uia_grant::Target,
    personal_uia_lifecycle::retirement::Holding, personal_uia_memory::custody,
    personal_uia_provision::open_private,
};

const MAX_CIPHERTEXT: u64 = 8 * 1024 * 1024;
pub(super) const MAX_PLAINTEXT: usize = 2 * 1024 * 1024;

pub(super) trait Journal: Default + Serialize + DeserializeOwned {
    const PURPOSE: &'static str;
    const FILE: &'static str;
    const LOCK: &'static str;
    fn valid(&self) -> bool;
    fn valid_for(&self, _instance: &AssistantInstanceKey) -> bool {
        self.valid()
    }
}

pub(super) struct Transaction<'a, T: Journal> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
    pub data: T,
}

impl<'a, T: Journal> Transaction<'a, T> {
    pub fn begin(instance: &'a File, key: &'a AssistantInstanceKey) -> Result<Self, HostError> {
        let lock = exclusive(instance, T::LOCK)?;
        let data = read(instance, key)?;
        Ok(Self {
            instance,
            key,
            lock,
            data,
        })
    }

    /// The caller can record a publication intent and then its exact receipt
    /// under the same lock, excluding a competing pause/withdrawal in between.
    pub fn save(&self) -> Result<(), HostError> {
        self.save_between(jiff::Timestamp::MIN, jiff::Timestamp::MAX)
    }

    /// Check the clock again at rename, after key access, encryption and
    /// writing the temporary file. The caller still holds authority locks.
    pub fn save_between(
        &self,
        earliest: jiff::Timestamp,
        deadline: jiff::Timestamp,
    ) -> Result<(), HostError> {
        self.save_guarded(earliest, deadline, || true)
    }

    pub fn save_guarded(
        &self,
        earliest: jiff::Timestamp,
        deadline: jiff::Timestamp,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !self.data.valid_for(self.key) {
            return Err(invalid());
        }
        let clear = Zeroizing::new(serde_json::to_vec(&self.data).map_err(|_| invalid())?);
        if clear.len() > MAX_PLAINTEXT {
            return Err(invalid());
        }
        let bytes = custody::seal(self.instance, T::PURPOSE, &scope::<T>(self.key)?, &clear)?;
        if bytes.len() as u64 > MAX_CIPHERTEXT
            || self.lock.metadata()?.nlink() != 1
            || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
        {
            return Err(invalid());
        }
        match write_atomic_at_checked(
            self.instance.as_fd(), OsStr::new(T::FILE), &bytes, AtomicWriteOptions::private(),
            || {
                let now = jiff::Timestamp::now();
                if now < earliest || now >= deadline
                    || self.lock.metadata()?.nlink() != 1
                    || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
                    || !authorized()
                    || jiff::Timestamp::now() >= deadline
                {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Speicherstatus der Personal-UIA-Zustellung unklar. Dieselbe Ereignis-ID erneut prüfen.".into(),
            )),
        }
    }
}

fn scope<T: Journal>(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.inbox/v1", T::PURPOSE, T::FILE, key))
        .map_err(|_| invalid())
}

pub(super) fn read<T: Journal>(
    instance: &File,
    key: &AssistantInstanceKey,
) -> Result<T, HostError> {
    require_private(instance)?;
    let path = Path::new(T::FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(T::default()),
        Some(EntryType::File) => {}
        Some(_) => return Err(invalid()),
    }
    let file = open_beneath(instance.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_CIPHERTEXT {
        return Err(invalid());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 != meta.len() || !same_file_at(instance.as_fd(), path, &file)? {
        return Err(invalid());
    }
    let clear = custody::open(instance, T::PURPOSE, &scope::<T>(key)?, &sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(invalid());
    }
    let data: T = serde_json::from_slice(&clear).map_err(|_| invalid())?;
    data.valid_for(key).then_some(data).ok_or_else(invalid)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn exclusive(instance: &File, name: &str) -> Result<File, HostError> {
    require_private(instance)?;
    let path = Path::new(name);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(invalid());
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
    lock.try_lock()
        .map_err(|_| HostError::Busy("Personal-UIA-Zustellung belegt.".into()))?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(instance.as_fd(), path, &lock)? {
        return Err(invalid());
    }
    Ok(lock)
}

pub(super) fn invalid() -> HostError {
    HostError::Storage("Die Personal-UIA-Zustellung ist nicht verfügbar.".into())
}

impl Journal for ConversationCheckpoint {
    const PURPOSE: &'static str = "conversation-checkpoint";
    const FILE: &'static str = "conversation-checkpoint-v1.sealed";
    const LOCK: &'static str = ".conversation-checkpoint.lock";

    fn valid(&self) -> bool {
        self.is_valid()
    }
}

impl ConversationCheckpoint {
    /// This takes no lock. A missing file is an empty checkpoint.
    pub(crate) fn read(instance: &File, key: &AssistantInstanceKey) -> Result<Self, HostError> {
        read(instance, key)
    }

    /// Store `body` as the only checkpoint of the assistant.
    pub(crate) fn replace(
        instance: &File,
        key: &AssistantInstanceKey,
        thread: &SessionId,
        body: serde_json::Value,
    ) -> Result<(), HostError> {
        let lock = exclusive(instance, Self::LOCK)?;
        // Derived data: the transcript still has everything. A damaged older
        // file is replaced instead of blocking every later save.
        let mut data = read::<Self>(instance, key).unwrap_or_default();
        if data.thread.as_ref() == Some(thread) && data.body.as_ref() == Some(&body) {
            return Ok(());
        }
        data.revision = data.revision.checked_add(1).ok_or_else(invalid)?;
        data.thread = Some(thread.clone());
        data.body = Some(body);
        Transaction {
            instance,
            key,
            lock,
            data,
        }
        .save()
    }
}

impl Target {
    /// What a retirement ends or keeps of the outreach. This takes no lock.
    pub(crate) fn outreach_holdings(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<Holding>, HostError> {
        holdings(&open_private(&self.instance_dir())?, &record.instance)
    }

    /// Stop the outreach and withdraw its sharing and the device releases of
    /// the notice inbox for a retirement. Stored notices stay.
    pub(crate) fn stop_outreach(&self, record: &PersonalUiaRecord) -> Result<(), HostError> {
        stop(&open_private(&self.instance_dir())?, &record.instance)
    }
}

fn holdings(instance: &File, key: &AssistantInstanceKey) -> Result<Vec<Holding>, HostError> {
    let outbox: Outbox = read(instance, key)?;
    let mut rows = Vec::new();
    if outbox.enabled || outbox.standing.is_some() {
        rows.push(Holding {
            revision: Some(outbox.revision),
            ..Holding::ends("outreach_policy", "outreach")
        });
    }
    for event in &outbox.events {
        let id = event.occurrence.to_string();
        match &event.state {
            State::Queued => rows.push(Holding {
                state: Some("queued"),
                ..Holding::ends("outreach_event", id)
            }),
            State::Composing { .. } => rows.push(Holding {
                state: Some("composing"),
                ..Holding::ends("outreach_event", id)
            }),
            // The message may already be in the transcript. It is neither
            // repeated nor reported as cancelled.
            State::Publishing { .. } => rows.push(Holding {
                state: Some("uncertain"),
                ..Holding::kept("outreach_event", id)
            }),
            State::Published { .. } | State::Suppressed { .. } => {}
        }
    }
    for index in 1..=outbox.sharing.len() {
        rows.push(Holding {
            revision: Some(outbox.revision),
            ..Holding::ends("outreach_sharing", index.to_string())
        });
    }
    let notices: Reminders = read(instance, key)?;
    for index in 1..=notices.sharing.len() {
        rows.push(Holding {
            revision: Some(notices.sharing_revision),
            ..Holding::ends("notice_sharing", index.to_string())
        });
    }
    if super::reflection::approved(instance, key)? {
        rows.push(Holding::ends("look_back", "look_back"));
    }
    Ok(rows)
}

/// A failure of one journal must not leave the releases of the other one.
fn stop(instance: &File, key: &AssistantInstanceKey) -> Result<(), HostError> {
    let outreach = stop_outbox(instance, key);
    let notices = withdraw_notices(instance, key);
    let look_back = super::reflection::stop(instance, key);
    outreach.and(notices).and(look_back)
}

fn withdraw_notices(instance: &File, key: &AssistantInstanceKey) -> Result<(), HostError> {
    if entry_type_at(instance.as_fd(), Path::new(Reminders::FILE))?.is_none()
        || read::<Reminders>(instance, key)?.sharing.is_empty()
    {
        return Ok(());
    }
    let mut journal = Transaction::<Reminders>::begin(instance, key)?;
    let revision = journal.data.next_sharing_revision()?;
    journal.data.sharing.clear();
    journal.data.sharing_revision = revision.get();
    journal.save()
}

fn stop_outbox(instance: &File, key: &AssistantInstanceKey) -> Result<(), HostError> {
    if entry_type_at(instance.as_fd(), Path::new(Outbox::FILE))?.is_none() {
        return Ok(());
    }
    let mut journal = Transaction::<Outbox>::begin(instance, key)?;
    let data = &mut journal.data;
    if !data.enabled
        && data.standing.is_none()
        && data.sharing.is_empty()
        && !data.events.iter().any(|event| event.state.cancellable())
    {
        return Ok(());
    }
    data.stop();
    data.standing = None;
    data.sharing.clear();
    data.advance()?;
    journal.save()
}

#[cfg(test)]
mod tests {
    use std::{fs::Permissions, num::NonZeroU64, os::unix::fs::PermissionsExt as _};

    use harw_types::{ContentDigest, DeviceId};
    use jiff::Timestamp;

    use super::super::{
        inbox::NoticeShare,
        policy::Update,
        tests::{approved, fixture, private_directory, timing},
    };
    use super::*;
    use crate::personal_uia_lifecycle::retirement::After;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn retirement_stops_waiting_events_and_keeps_an_uncertain_publication() -> TestResult {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let instance = open_private(root.path())?;
        let key = fixture()?.0.instance;
        assert!(holdings(&instance, &key)?.is_empty());
        stop(&instance, &key)?;
        assert_eq!(std::fs::read_dir(root.path())?.count(), 0);

        let now = Timestamp::now();
        let mut journal = Transaction::<Outbox>::begin(&instance, &key)?;
        let started = journal
            .data
            .issue(approved("sketch", now)?, timing(now)?, now)?;
        journal
            .data
            .issue(approved("garden", now)?, timing(now)?, now)?;
        let index = journal.data.index(started)?;
        let event = &mut journal.data.events[index];
        event.attempted_at = Some(event.created_at);
        event.state = State::Publishing {
            epoch: NonZeroU64::MIN,
            text_digest: ContentDigest::of(b"text"),
        };
        journal.save()?;
        drop(journal);

        let rows = holdings(&instance, &key)?;
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows.iter().filter(|row| row.after == After::Ends).count(),
            2
        );
        for _ in 0..2 {
            stop(&instance, &key)?;
            let rows = holdings(&instance, &key)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, started.to_string());
            assert_eq!(rows[0].state, Some("uncertain"));
            assert!(rows[0].after == After::Kept);
        }
        Ok(())
    }

    fn share_notices(instance: &File, key: &AssistantInstanceKey) -> TestResult {
        let mut journal = Transaction::<Reminders>::begin(instance, key)?;
        let revision = journal.data.next_sharing_revision()?;
        journal.data.sharing_revision = revision.get();
        journal.data.sharing.push(NoticeShare {
            device: DeviceId::try_from_str("phone")?,
            binding: ContentDigest::of(b"binding"),
            expires_at: Timestamp::MAX,
            revision,
            epoch: None,
        });
        journal.save()?;
        Ok(())
    }

    #[test]
    fn retirement_withdraws_the_notice_releases_without_an_outreach_policy() -> TestResult {
        let (folder, instance) = private_directory()?;
        let key = fixture()?.0.instance;
        share_notices(&instance, &key)?;
        let rows = holdings(&instance, &key)?;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].kind, rows[0].id.as_str()), ("notice_sharing", "1"));
        assert_eq!(rows[0].revision, Some(1));
        for _ in 0..2 {
            stop(&instance, &key)?;
            assert!(holdings(&instance, &key)?.is_empty());
            // The second call finds nothing to withdraw.
            assert_eq!(read::<Reminders>(&instance, &key)?.sharing_revision, 2);
        }
        assert!(!folder.path().join(Outbox::FILE).exists());
        assert!(!folder.path().join(Outbox::LOCK).exists());
        Ok(())
    }

    #[test]
    fn retirement_ends_the_standing_choice_and_both_kinds_of_release() -> TestResult {
        let (_folder, instance) = private_directory()?;
        let key = fixture()?.0.instance;
        share_notices(&instance, &key)?;
        let mut journal = Transaction::<Outbox>::begin(&instance, &key)?;
        journal.data.change(Update::Interval(48))?;
        journal.save()?;
        drop(journal);
        assert_eq!(holdings(&instance, &key)?.len(), 2);
        stop(&instance, &key)?;
        assert!(holdings(&instance, &key)?.is_empty());
        let stored = read::<Outbox>(&instance, &key)?;
        assert!(stored.standing.is_none() && stored.revision == 2);
        stop(&instance, &key)?;
        assert_eq!(read::<Outbox>(&instance, &key)?.revision, 2);
        Ok(())
    }

    #[test]
    fn a_conversation_checkpoint_is_sealed_for_its_assistant_and_kept_once() -> TestResult {
        let (folder, instance) = private_directory()?;
        let key = fixture()?.0.instance;
        let thread = SessionId::try_from_str("session")?;
        let path = folder.path().join(ConversationCheckpoint::FILE);
        let load = || ConversationCheckpoint::read(&instance, &key);
        assert_eq!(load()?.revision, 0);
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);

        let text = "They planned the raised garden beds.";
        let body = serde_json::json!({ "items": [text] });
        for _ in 0..2 {
            // The second call finds the same checkpoint.
            ConversationCheckpoint::replace(&instance, &key, &thread, body.clone())?;
            assert_eq!(load()?.revision, 1);
        }
        assert_eq!(load()?.body_of(&thread), Some(body.clone()));
        let other = SessionId::try_from_str("other")?;
        assert!(load()?.body_of(&other).is_none());
        let sealed = std::fs::read(&path)?;
        assert!(
            !sealed
                .windows(text.len())
                .any(|part| part == text.as_bytes())
        );
        let mut foreign = key.clone();
        foreign.scope.user_id = "u_20000000000000000000000000000000".into();
        assert!(ConversationCheckpoint::read(&instance, &foreign).is_err());

        let later = serde_json::json!({ "items": ["later"] });
        ConversationCheckpoint::replace(&instance, &key, &thread, later.clone())?;
        assert_eq!(load()?.revision, 2);
        assert_eq!(load()?.body_of(&thread), Some(later));
        // The outreach neither sees nor ends it.
        assert!(holdings(&instance, &key)?.is_empty());
        stop(&instance, &key)?;
        assert_eq!(load()?.revision, 2);
        assert!(!folder.path().join(Outbox::FILE).exists());
        assert!(!folder.path().join(Reminders::FILE).exists());
        Ok(())
    }

    #[test]
    fn a_damaged_conversation_checkpoint_is_replaced_by_the_next_one() -> TestResult {
        let (folder, instance) = private_directory()?;
        let key = fixture()?.0.instance;
        let thread = SessionId::try_from_str("session")?;
        let body = serde_json::json!({ "items": [] });
        let replace = |body| ConversationCheckpoint::replace(&instance, &key, &thread, body);
        replace(body.clone())?;
        // Overwriting keeps the private mode of the file.
        std::fs::write(folder.path().join(ConversationCheckpoint::FILE), b"{}")?;
        assert!(ConversationCheckpoint::read(&instance, &key).is_err());
        replace(body.clone())?;
        let stored = ConversationCheckpoint::read(&instance, &key)?;
        assert_eq!(stored.body_of(&thread), Some(body.clone()));

        // A busy lock or a body without the expected form stores nothing.
        let busy = exclusive(&instance, ConversationCheckpoint::LOCK)?;
        assert!(matches!(replace(body.clone()), Err(HostError::Busy(_))));
        drop(busy);
        assert!(replace(serde_json::json!("text")).is_err());
        let stored = ConversationCheckpoint::read(&instance, &key)?;
        assert_eq!(stored.body_of(&thread), Some(body));
        Ok(())
    }
}
