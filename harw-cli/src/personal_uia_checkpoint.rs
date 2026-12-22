//! Durable summary of one long personal conversation. It replaces older turns
//! only in what the model sees, the transcript itself stays complete. The body
//! is private conversation content: it is stored sealed and never logged. A
//! conversation that its owner excluded from memory has no stored summary.

use std::{
    fs::File,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{
    EntryType, OpenMode, ensure_private_regular, entry_type_at, open_beneath, same_file_at,
    unlink_at,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    personal_uia_grant::open_child,
    personal_uia_persona::learning::may_remember,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::{personal_uia::load_profile, remote_state_dir_for_profile},
};

/// Both names must equal the ones of the sealed journal in the outreach storage.
const FILE: &str = "conversation-checkpoint-v1.sealed";
const LOCK: &str = ".conversation-checkpoint.lock";

/// The only checkpoint of an assistant. It names its thread, which is the
/// canonical session. Reading and writing are in the sealed outreach storage.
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

/// Whether a summary is stored. This opens and decrypts nothing.
pub(crate) fn present(instance: &File) -> Result<bool, HostError> {
    Ok(entry_type_at(instance.as_fd(), Path::new(FILE))?.is_some())
}

/// Remove the stored summary without opening its content. This waits for no
/// running save: a busy lock is an error and the file stays.
pub(crate) fn erase(instance: &File) -> Result<(), HostError> {
    if !present(instance)? {
        return Ok(());
    }
    let directory = instance.as_fd();
    let lock_path = Path::new(LOCK);
    if entry_type_at(directory, lock_path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(HostError::Revoked);
    }
    let lock = open_beneath(
        directory,
        lock_path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("conversation summary in use".into()))?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(directory, lock_path, &lock)? {
        return Err(HostError::Revoked);
    }
    let path = Path::new(FILE);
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

/// Connect the composer of one assistant with its sealed checkpoint. This
/// itself reads and writes nothing.
pub(crate) fn mount(composer: &PersonalUiaComposer, home: &Path, record: &PersonalUiaRecord) {
    let place = Arc::new(Place {
        home: home.to_path_buf(),
        instance: record.instance.clone(),
        thread: record.canonical_session.clone(),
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
    thread: SessionId,
}

impl Place {
    /// The private directory of the assistant. A missing one is never created.
    fn directory(&self) -> Result<File, HostError> {
        let profile = harw_home::active_profile_name(&self.home);
        let remote = remote_state_dir_for_profile(&self.home, &profile)
            .map_err(|_| HostError::NotFound)?;
        let remote = open_private(&remote)?;
        let slot = load_profile(&remote)?
            .slot(&self.instance)
            .ok_or(HostError::NotFound)?;
        slot.open_root(&open_child(&remote, STORE)?, &self.instance)
    }

    fn load(&self) -> Result<Option<Value>, HostError> {
        let directory = self.directory()?;
        if !may_remember(&directory, &self.thread) {
            // The exclusion normally removed the file already.
            let _ = erase(&directory);
            return Ok(None);
        }
        ConversationCheckpoint::read(&directory, &self.instance)
            .map(|stored| stored.body_of(&self.thread))
    }

    /// An excluded conversation stores nothing. That is no failed save.
    fn save(&self, body: Value) -> Result<(), HostError> {
        let directory = self.directory()?;
        if !may_remember(&directory, &self.thread) {
            return Ok(());
        }
        ConversationCheckpoint::replace(&directory, &self.instance, &self.thread, body)?;
        // The owner may have excluded the conversation during the save.
        if !may_remember(&directory, &self.thread) {
            erase(&directory)?;
        }
        Ok(())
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
