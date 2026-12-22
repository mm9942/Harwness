//! Durable summary of one long personal conversation. It replaces older turns
//! only in what the model sees, the transcript itself stays complete. The body
//! is private conversation content: it is stored sealed and never logged.

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_protocol::uia::AssistantInstanceKey;
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    personal_uia_grant::open_child,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::{personal_uia::load_profile, remote_state_dir_for_profile},
};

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
        ConversationCheckpoint::read(&self.directory()?, &self.instance)
            .map(|stored| stored.body_of(&self.thread))
    }

    fn save(&self, body: Value) -> Result<(), HostError> {
        ConversationCheckpoint::replace(&self.directory()?, &self.instance, &self.thread, body)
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
}
