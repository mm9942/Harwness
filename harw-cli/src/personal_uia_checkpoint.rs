//! Durable summary of one long personal conversation. It replaces older turns
//! only in what the model sees, the transcript itself stays complete. The body
//! is private conversation content: it is stored sealed and never logged. A
//! conversation that its owner excluded from memory has no stored summary. The
//! summaries of the named threads are in a file of their own, so neither kind
//! can replace the other.

use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, unlink_at, write_atomic_at_checked,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaRecord, ThreadKey},
};
use harw_types::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::open_child,
    personal_uia_memory::custody,
    personal_uia_persona::learning::may_remember,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::{personal_uia::load_profile, remote_state_dir_for_profile},
};

/// Both names must equal the ones of the sealed journal in the outreach storage.
const FILE: &str = "conversation-checkpoint-v1.sealed";
const LOCK: &str = ".conversation-checkpoint.lock";

const THREADS_VERSION: u8 = 1;
const THREADS_PURPOSE: &str = "thread-checkpoints";
const THREADS_FILE: &str = "thread-checkpoints-v1.sealed";
const THREADS_LOCK: &str = ".thread-checkpoints.lock";
/// As many as an assistant can have named threads.
const MAX_THREADS: usize = 64;
const MAX_PLAINTEXT: usize = 2 * 1024 * 1024;
const MAX_CIPHERTEXT: u64 = 8 * 1024 * 1024;
/// Together about 100 ms. The holder writes one file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

/// The only checkpoint of the canonical conversation. It names its thread,
/// which is the canonical session. Reading and writing are in the sealed
/// outreach storage.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConversationCheckpoint {
    pub(crate) revision: u64,
    pub(crate) thread: Option<SessionId>,
    pub(crate) body: Option<Value>,
}

impl ConversationCheckpoint {
    pub(crate) fn is_valid(&self) -> bool {
        match (&self.thread, &self.body) {
            (None, None) => self.revision == 0,
            (Some(_), Some(body)) => self.revision > 0 && body.is_object(),
            _ => false,
        }
    }

    /// The body, if it belongs to exactly this thread.
    pub(crate) fn body_of(self, thread: &SessionId) -> Option<Value> {
        self.body.filter(|_| self.thread.as_ref() == Some(thread))
    }
}

/// The summary of one named thread.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadRow {
    thread: SessionId,
    revision: u64,
    body: Value,
}

/// The summaries of the named threads, in the order of their last save.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadCheckpoints {
    version: u8,
    rows: Vec<ThreadRow>,
}

impl Default for ThreadCheckpoints {
    fn default() -> Self {
        Self {
            version: THREADS_VERSION,
            rows: Vec::new(),
        }
    }
}

impl ThreadCheckpoints {
    fn valid(&self) -> bool {
        self.version == THREADS_VERSION
            && self.rows.len() <= MAX_THREADS
            && self.rows.iter().enumerate().all(|(i, row)| {
                ThreadKey::from_session(&row.thread).is_some()
                    && row.revision > 0
                    && row.body.is_object()
                    && !self.rows[..i]
                        .iter()
                        .any(|other| other.thread == row.thread)
            })
    }

    /// This takes no lock. A missing file is an empty list.
    fn read(instance: &File, key: &AssistantInstanceKey) -> Result<Self, HostError> {
        let path = Path::new(THREADS_FILE);
        match entry_type_at(instance.as_fd(), path)? {
            None => return Ok(Self::default()),
            Some(EntryType::File) => {}
            Some(_) => return Err(HostError::Revoked),
        }
        let file = open_beneath(instance.as_fd(), path, OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let meta = file.metadata()?;
        if meta.nlink() != 1 || meta.len() > MAX_CIPHERTEXT {
            return Err(HostError::Revoked);
        }
        let mut sealed = Vec::new();
        (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
        let clear = custody::open(instance, THREADS_PURPOSE, &threads_scope(key)?, &sealed)?;
        if clear.len() > MAX_PLAINTEXT {
            return Err(HostError::Revoked);
        }
        let stored: Self = serde_json::from_slice(&clear).map_err(|_| HostError::Revoked)?;
        stored.valid().then_some(stored).ok_or(HostError::Revoked)
    }

    /// Replace the summary of one thread. Without a body it is removed.
    fn replace(
        instance: &File,
        key: &AssistantInstanceKey,
        thread: &SessionId,
        body: Option<Value>,
    ) -> Result<(), HostError> {
        let lock = locked(instance, THREADS_LOCK, LOCK_TRIES)?;
        // Derived data: the transcripts still have everything. A damaged older
        // file is replaced instead of blocking every later save.
        let mut stored = Self::read(instance, key).unwrap_or_default();
        let previous = stored
            .rows
            .iter()
            .position(|row| &row.thread == thread)
            .map(|index| stored.rows.remove(index));
        let revision = previous.as_ref().map_or(0, |row| row.revision);
        if previous.as_ref().map(|row| &row.body) == body.as_ref() {
            return Ok(());
        }
        if let Some(body) = body {
            stored.rows.push(ThreadRow {
                thread: thread.clone(),
                revision: revision.checked_add(1).ok_or(HostError::Revoked)?,
                body,
            });
        }
        let surplus = stored.rows.len().saturating_sub(MAX_THREADS);
        stored.rows.drain(..surplus);
        let clear = loop {
            let clear =
                Zeroizing::new(serde_json::to_vec(&stored).map_err(|_| HostError::Revoked)?);
            if clear.len() <= MAX_PLAINTEXT {
                break clear;
            }
            // The thread without a recent save summarises itself again. The
            // new summary itself is never dropped for an older one.
            if stored.rows.len() < 2 {
                return Err(HostError::Revoked);
            }
            stored.rows.remove(0);
        };
        if !stored.valid() {
            return Err(HostError::Revoked);
        }
        let sealed = custody::seal(instance, THREADS_PURPOSE, &threads_scope(key)?, &clear)?;
        if sealed.len() as u64 > MAX_CIPHERTEXT {
            return Err(HostError::Revoked);
        }
        match write_atomic_at_checked(
            instance.as_fd(),
            OsStr::new(THREADS_FILE),
            &sealed,
            AtomicWriteOptions::private(),
            || {
                if same_file_at(instance.as_fd(), Path::new(THREADS_LOCK), &lock)? {
                    Ok(())
                } else {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                }
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "conversation summary state is uncertain".into(),
            )),
        }
    }
}

fn threads_scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.thread-checkpoints/v1", THREADS_FILE, key))
        .map_err(|_| HostError::Revoked)
}

/// Whether a summary of any conversation is stored. This opens and decrypts
/// nothing.
pub(crate) fn present(instance: &File) -> Result<bool, HostError> {
    for file in [FILE, THREADS_FILE] {
        if entry_type_at(instance.as_fd(), Path::new(file))?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Remove the stored summaries of all conversations without opening their
/// content. This waits for no running save: a busy lock is an error and its
/// file stays. The other file is removed all the same.
pub(crate) fn erase(instance: &File) -> Result<(), HostError> {
    let canonical = remove(instance, FILE, LOCK);
    let threads = remove(instance, THREADS_FILE, THREADS_LOCK);
    canonical.and(threads)
}

fn remove(instance: &File, file: &str, lock: &str) -> Result<(), HostError> {
    let (directory, path) = (instance.as_fd(), Path::new(file));
    if entry_type_at(directory, path)?.is_none() {
        return Ok(());
    }
    let _lock = locked(instance, lock, 1)?;
    match entry_type_at(directory, path)? {
        None => return Ok(()),
        Some(EntryType::File) => {}
        Some(_) => return Err(HostError::Revoked),
    }
    let file = open_beneath(directory, path, OpenMode::read_only())?;
    if file.metadata()?.nlink() != 1 || !same_file_at(directory, path, &file)? {
        return Err(HostError::Revoked);
    }
    unlink_at(directory, path)?;
    Ok(instance.sync_all()?)
}

/// The exclusive right to change one of the files.
fn locked(instance: &File, name: &str, tries: u32) -> Result<File, HostError> {
    let (directory, path) = (instance.as_fd(), Path::new(name));
    if entry_type_at(directory, path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(HostError::Revoked);
    }
    let lock = open_beneath(
        directory,
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    for attempt in 1.. {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if attempt < tries => std::thread::sleep(LOCK_POLL),
            Err(_) => return Err(HostError::Busy("conversation summary in use".into())),
        }
    }
    if lock.metadata()?.nlink() != 1 || !same_file_at(directory, path, &lock)? {
        return Err(HostError::Revoked);
    }
    Ok(lock)
}

/// Connect the composer of one conversation with its sealed checkpoint. The
/// composer names the conversation, which can be a named thread. This itself
/// reads and writes nothing.
pub(crate) fn mount(composer: &PersonalUiaComposer, home: &Path, record: &PersonalUiaRecord) {
    let place = Arc::new(Place {
        home: home.to_path_buf(),
        instance: record.instance.clone(),
        canonical: record.canonical_session.clone(),
        thread: composer.binding().canonical_session.clone(),
    });
    let target = Arc::clone(&place);
    composer.keep_checkpoints(
        Arc::new(move || place.load().ok().flatten()),
        // The composer reports a failure without any detail.
        Arc::new(move |body| target.save(body).is_ok()),
    );
}

struct Place {
    home: PathBuf,
    instance: AssistantInstanceKey,
    canonical: SessionId,
    /// The canonical session or that of a named thread.
    thread: SessionId,
}

/// The private directory of an assistant. A missing one is never created.
pub(crate) fn directory(home: &Path, instance: &AssistantInstanceKey) -> Result<File, HostError> {
    let profile = harw_home::active_profile_name(home);
    let remote = remote_state_dir_for_profile(home, &profile).map_err(|_| HostError::NotFound)?;
    let remote = open_private(&remote)?;
    let slot = load_profile(&remote)?
        .slot(instance)
        .ok_or(HostError::NotFound)?;
    slot.open_root(&open_child(&remote, STORE)?, instance)
}

impl Place {
    fn directory(&self) -> Result<File, HostError> {
        directory(&self.home, &self.instance)
    }

    /// Without the canonical conversation nothing of this assistant is
    /// remembered. A thread can also be excluded alone.
    fn load(&self) -> Result<Option<Value>, HostError> {
        let directory = self.directory()?;
        if !may_remember(&directory, &self.canonical) {
            // The exclusion normally removed the files already.
            let _ = erase(&directory);
            return Ok(None);
        }
        if self.thread == self.canonical {
            return ConversationCheckpoint::read(&directory, &self.instance)
                .map(|stored| stored.body_of(&self.thread));
        }
        if !may_remember(&directory, &self.thread) {
            let _ = self.forget_thread(&directory);
            return Ok(None);
        }
        Ok(ThreadCheckpoints::read(&directory, &self.instance)?
            .rows
            .into_iter()
            .find(|row| row.thread == self.thread)
            .map(|row| row.body))
    }

    /// An excluded conversation stores nothing. That is no failed save.
    fn save(&self, body: Value) -> Result<(), HostError> {
        let directory = self.directory()?;
        if !may_remember(&directory, &self.canonical) || !may_remember(&directory, &self.thread) {
            return Ok(());
        }
        if self.thread == self.canonical {
            ConversationCheckpoint::replace(&directory, &self.instance, &self.thread, body)?;
        } else {
            ThreadCheckpoints::replace(&directory, &self.instance, &self.thread, Some(body))?;
        }
        // The owner may have excluded the conversation during the save.
        if !may_remember(&directory, &self.canonical) {
            erase(&directory)?;
        } else if !may_remember(&directory, &self.thread) {
            self.forget_thread(&directory)?;
        }
        Ok(())
    }

    /// The summaries of the other conversations stay.
    fn forget_thread(&self, directory: &File) -> Result<(), HostError> {
        if entry_type_at(directory.as_fd(), Path::new(THREADS_FILE))?.is_none() {
            return Ok(());
        }
        ThreadCheckpoints::replace(directory, &self.instance, &self.thread, None)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use harw_protocol::uia::{AssistantInstanceId, AssistantScope};
    use harw_types::{NodeId, TenantId};
    use serde_json::json;

    use super::*;
    use crate::session_serve_remote::personal_uia::{CONFIG_FILE, Config};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_checkpoint_needs_a_revision_a_thread_and_an_object() -> TestResult {
        let thread = SessionId::try_from_str("session")?;
        let stored = |revision, thread: Option<&SessionId>, body| ConversationCheckpoint {
            revision,
            thread: thread.cloned(),
            body,
        };
        assert!(ConversationCheckpoint::default().is_valid());
        assert!(stored(1, Some(&thread), Some(json!({}))).is_valid());
        for invalid in [
            stored(1, None, None),
            stored(0, Some(&thread), Some(json!({}))),
            stored(1, Some(&thread), None),
            stored(1, None, Some(json!({}))),
            stored(1, Some(&thread), Some(json!("text"))),
        ] {
            assert!(!invalid.is_valid());
        }
        let other = SessionId::try_from_str("other")?;
        let body = || stored(1, Some(&thread), Some(json!({ "items": [] })));
        assert!(body().body_of(&other).is_none());
        assert_eq!(body().body_of(&thread), Some(json!({ "items": [] })));
        Ok(())
    }

    #[test]
    fn the_directory_comes_from_the_profile_and_is_never_created() -> TestResult {
        let home = tempfile::tempdir()?;
        let place = Place {
            home: home.path().to_path_buf(),
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("server")?,
                    issuer_key_fingerprint: [2; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "u_10000000000000000000000000000000".into(),
                },
                instance_id: AssistantInstanceId::parse("first")?,
            },
            canonical: SessionId::try_from_str("session")?,
            thread: SessionId::try_from_str("session")?,
        };
        let body = json!({ "items": ["a private summary"] });
        assert!(place.load().is_err() && place.save(body.clone()).is_err());
        assert_eq!(fs::read_dir(home.path())?.count(), 0);

        let profile = harw_home::active_profile_name(home.path());
        let remote = remote_state_dir_for_profile(home.path(), &profile)?;
        let store = remote.join(STORE);
        fs::create_dir_all(&store)?;
        for directory in [&remote, &store] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        // An assistant outside the profile index has no place.
        assert!(place.load().is_err() && place.save(body.clone()).is_err());
        let config = remote.join(CONFIG_FILE);
        fs::write(
            &config,
            serde_json::to_vec(&Config {
                version: 1,
                owner: place.instance.scope.clone(),
                instance: place.instance.instance_id.clone(),
            })?,
        )?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        assert_eq!(place.load()?, None);
        assert_eq!(fs::read_dir(&store)?.count(), 0);
        place.save(body.clone())?;
        assert_eq!(place.load()?, Some(body));
        let foreign = Place {
            canonical: SessionId::try_from_str("other")?,
            thread: SessionId::try_from_str("other")?,
            ..place
        };
        assert_eq!(foreign.load()?, None);
        Ok(())
    }

    /// One assistant with its private directory.
    fn mounted(home: &Path) -> Result<(Place, PathBuf), Box<dyn std::error::Error>> {
        let place = Place {
            home: home.to_path_buf(),
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("server")?,
                    issuer_key_fingerprint: [2; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "u_10000000000000000000000000000000".into(),
                },
                instance_id: AssistantInstanceId::parse("first")?,
            },
            canonical: SessionId::try_from_str("session")?,
            thread: SessionId::try_from_str("session")?,
        };
        let profile = harw_home::active_profile_name(home);
        let remote = remote_state_dir_for_profile(home, &profile)?;
        let store = remote.join(STORE);
        fs::create_dir_all(&store)?;
        for directory in [&remote, &store] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        private(
            &remote.join(CONFIG_FILE),
            &serde_json::to_vec(&Config {
                version: 1,
                owner: place.instance.scope.clone(),
                instance: place.instance.instance_id.clone(),
            })?,
        )?;
        Ok((place, store))
    }

    fn private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        fs::write(path, bytes)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    #[test]
    fn an_excluded_conversation_keeps_no_summary() -> TestResult {
        let home = tempfile::tempdir()?;
        let (place, store) = mounted(home.path())?;
        let body = json!({ "items": ["a private summary"] });
        let summary = store.join(FILE);
        let switch = store.join(".personal-conversation-memory.json");
        place.save(body.clone())?;
        assert!(summary.exists() && present(&place.directory()?)?);

        // Another excluded conversation changes nothing here.
        private(&switch, br#"{"version":1,"excluded":["other"]}"#)?;
        assert_eq!(place.load()?, Some(body.clone()));
        for excluded in [r#"{"version":1,"excluded":["session"]}"#, "damaged"] {
            fs::remove_file(&switch)?;
            place.save(body.clone())?;
            assert!(summary.exists());
            private(&switch, excluded.as_bytes())?;
            assert_eq!(place.load()?, None);
            assert!(!summary.exists());
            place.save(body.clone())?;
            assert!(!summary.exists());
        }
        fs::remove_file(&switch)?;
        assert_eq!(place.load()?, None);
        place.save(body.clone())?;
        assert_eq!(place.load()?, Some(body));
        Ok(())
    }

    /// A named thread of the same assistant.
    fn thread_of(place: &Place, digit: char) -> Result<Place, Box<dyn std::error::Error>> {
        let digits: String = std::iter::repeat_n(digit, 64).collect();
        Ok(Place {
            home: place.home.clone(),
            instance: place.instance.clone(),
            canonical: place.canonical.clone(),
            thread: SessionId::try_from_str(format!("uia-thread-{digits}"))?,
        })
    }

    #[test]
    fn a_thread_and_the_canonical_conversation_never_replace_each_other() -> TestResult {
        let home = tempfile::tempdir()?;
        let (place, store) = mounted(home.path())?;
        let (one, two) = (thread_of(&place, 'a')?, thread_of(&place, 'b')?);
        let body = |text: &str| json!({ "items": [text] });
        place.save(body("main"))?;
        let canonical = fs::read(store.join(FILE))?;
        one.save(body("one"))?;
        two.save(body("two"))?;
        one.save(body("one again"))?;
        assert_eq!(fs::read(store.join(FILE))?, canonical);
        let threads = fs::read(store.join(THREADS_FILE))?;
        place.save(body("main again"))?;
        assert_eq!(fs::read(store.join(THREADS_FILE))?, threads);
        assert_eq!(place.load()?, Some(body("main again")));
        assert_eq!(one.load()?, Some(body("one again")));
        assert_eq!(two.load()?, Some(body("two")));
        assert_eq!(thread_of(&place, 'c')?.load()?, None);

        // Derived data, so a damaged file does not block the next save.
        private(&store.join(THREADS_FILE), b"damaged")?;
        assert!(one.load().is_err());
        one.save(body("one"))?;
        assert_eq!(one.load()?, Some(body("one")));
        assert_eq!(place.load()?, Some(body("main again")));
        Ok(())
    }

    #[test]
    fn many_long_summaries_drop_only_the_oldest() -> TestResult {
        let home = tempfile::tempdir()?;
        let (place, _store) = mounted(home.path())?;
        let long = json!({ "items": ["x".repeat(MAX_PLAINTEXT / 2 - 4096)] });
        let threads = ['a', 'b', 'c'].map(|digit| thread_of(&place, digit));
        let [one, two, three] = threads;
        let (one, two, three) = (one?, two?, three?);
        one.save(long.clone())?;
        two.save(long.clone())?;
        assert!(one.load()?.is_some() && two.load()?.is_some());
        three.save(long.clone())?;
        assert_eq!(one.load()?, None);
        assert!(two.load()?.is_some() && three.load()?.is_some());
        // One that never fits changes nothing.
        let endless = json!({ "items": ["x".repeat(MAX_PLAINTEXT)] });
        assert!(one.save(endless).is_err());
        assert!(two.load()?.is_some() && three.load()?.is_some());
        Ok(())
    }

    #[test]
    fn an_exclusion_covers_the_threads_and_one_thread_only_itself() -> TestResult {
        let home = tempfile::tempdir()?;
        let (place, store) = mounted(home.path())?;
        let (one, two) = (thread_of(&place, 'a')?, thread_of(&place, 'b')?);
        let body = json!({ "items": ["a private summary"] });
        let switch = store.join(".personal-conversation-memory.json");
        for conversation in [&place, &one, &two] {
            conversation.save(body.clone())?;
        }
        let excluded = json!({ "version": 1, "excluded": [one.thread.as_str()] });
        private(&switch, &serde_json::to_vec(&excluded)?)?;
        assert_eq!(one.load()?, None);
        one.save(body.clone())?;
        fs::remove_file(&switch)?;
        assert_eq!(one.load()?, None);
        assert_eq!(place.load()?, Some(body.clone()));
        assert_eq!(two.load()?, Some(body.clone()));

        private(&switch, br#"{"version":1,"excluded":["session"]}"#)?;
        assert_eq!(two.load()?, None);
        two.save(body.clone())?;
        assert!(!store.join(FILE).exists() && !store.join(THREADS_FILE).exists());
        assert!(!present(&place.directory()?)?);

        // Each file alone counts, and one busy lock does not keep the other.
        fs::remove_file(&switch)?;
        two.save(body.clone())?;
        let directory = place.directory()?;
        assert!(present(&directory)?);
        place.save(body)?;
        let lock = fs::File::open(store.join(LOCK))?;
        lock.lock()?;
        assert!(matches!(erase(&directory), Err(HostError::Busy(_))));
        assert!(store.join(FILE).exists() && !store.join(THREADS_FILE).exists());
        Ok(())
    }

    #[test]
    fn the_removal_waits_for_no_running_save_and_can_repeat() -> TestResult {
        let home = tempfile::tempdir()?;
        let (place, store) = mounted(home.path())?;
        let directory = place.directory()?;
        erase(&directory)?;
        assert_eq!(
            fs::read_dir(&store)?.count(),
            0,
            "nothing to remove, no lock"
        );
        place.save(json!({ "items": [] }))?;
        let lock = fs::File::open(store.join(LOCK))?;
        lock.lock()?;
        assert!(matches!(erase(&directory), Err(HostError::Busy(_))));
        assert!(present(&directory)?);
        drop(lock);
        erase(&directory)?;
        erase(&directory)?;
        assert!(!present(&directory)?);
        Ok(())
    }
}
