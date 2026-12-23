//! Sessions of the named conversations of one instance. A session follows from
//! the instance, its canonical session and the thread ID, and the ownership file
//! proves that it was reserved. Names and order belong to a store outside.

use std::path::Path;

use harw_protocol::uia::AssistantInstanceRef;
use harw_types::{ContentDigest, SessionId, ThreadId};

use super::{PersonalUiaCatalog, PersonalUiaRecord, SessionOwner};
use crate::HostError;

const PREFIX: &str = "uia-thread-";
const MAX_THREAD_ID_BYTES: usize = 96;

/// Identity of one named conversation. It never authorizes anything.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ThreadKey(ContentDigest);

impl ThreadKey {
    /// # Errors
    /// Refuses a malformed thread ID.
    pub fn of(record: &PersonalUiaRecord, thread: &ThreadId) -> Result<Self, HostError> {
        let id = thread.as_str();
        if id.is_empty()
            || id.len() > MAX_THREAD_ID_BYTES
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(HostError::Protocol("invalid personal UIA thread".into()));
        }
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.thread-session/v1",
            &record.instance,
            &record.canonical_session,
            id,
        ))
        .map_err(|_| HostError::Protocol("could not encode personal UIA thread".into()))?;
        Ok(Self(ContentDigest::of(&bytes)))
    }

    #[must_use]
    pub fn session(self) -> SessionId {
        SessionId::from_str(format!("{PREFIX}{}", self.0))
    }

    /// Only the exact form that [`Self::session`] writes.
    #[must_use]
    pub fn from_session(session: &SessionId) -> Option<Self> {
        let digest = session.as_str().strip_prefix(PREFIX)?;
        let key = Self(digest.parse().ok()?);
        // The parser also takes uppercase digits.
        (key.session() == *session).then_some(key)
    }
}

impl PersonalUiaRecord {
    /// Whether a session has the form of a conversation of a personal instance:
    /// the canonical one or that of a named thread. This is only a check of the
    /// form. The host proves the ownership at every send.
    #[must_use]
    pub fn may_name_session(&self, session: &SessionId) -> bool {
        &self.canonical_session == session || ThreadKey::from_session(session).is_some()
    }
}

impl PersonalUiaCatalog {
    /// The session of a thread, if it is reserved.
    pub(crate) fn thread_session(
        &self,
        record: &PersonalUiaRecord,
        thread: &ThreadId,
    ) -> Result<Option<SessionId>, HostError> {
        let owner = SessionOwner::of(ThreadKey::of(record, thread)?.session(), &record.instance);
        Ok(self.session_reserved(&owner)?.then_some(owner.session))
    }

    /// Reserve the session of a thread. This can repeat. The caller already
    /// holds the shared catalog lock and must never take the exclusive one
    /// here. As with the read position, that is enough: all writers of this
    /// file write the same bytes, and the write is atomic.
    ///
    /// # Errors
    /// Refuses a malformed ID and a session with another owner.
    pub fn reserve_thread_session(
        &self,
        record: &PersonalUiaRecord,
        thread: &ThreadId,
    ) -> Result<SessionId, HostError> {
        let owner = SessionOwner::of(ThreadKey::of(record, thread)?.session(), &record.instance);
        if !self.session_reserved(&owner)? {
            self.write_entry(&owner.name(), &Self::encode(&owner)?)?;
        }
        Ok(owner.session)
    }

    /// Reserve the session of a thread which the instance's own store lists.
    /// `Busy` means that the catalog was in use and nothing was reserved.
    pub(crate) fn ensure_thread_session(
        &self,
        instance: &AssistantInstanceRef,
        thread: &ThreadId,
    ) -> Result<SessionId, HostError> {
        let record = self
            .read_for_coordinator(instance)?
            .ok_or(HostError::NotFound)?;
        if let Some(session) = self.thread_session(&record, thread)? {
            return Ok(session);
        }
        let _lock = self
            .try_read_lock()
            .map_err(|_| HostError::Busy("personal UIA catalog in use".into()))?;
        let record = self
            .read_for_coordinator(instance)?
            .ok_or(HostError::NotFound)?;
        self.reserve_thread_session(&record, thread)
    }

    /// Whether a session is a conversation of exactly this instance.
    pub(super) fn holds_session(
        &self,
        current: &PersonalUiaRecord,
        session: &SessionId,
    ) -> Result<bool, HostError> {
        if &current.canonical_session == session {
            return Ok(true);
        }
        if ThreadKey::from_session(session).is_none() {
            return Ok(false);
        }
        let owner = SessionOwner::of(session.clone(), &current.instance);
        Ok(self
            .read_private::<SessionOwner>(Path::new(&owner.name()))?
            .is_some_and(|stored| stored == owner))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::Permissions, num::NonZeroU64, os::unix::fs::PermissionsExt as _};

    use harw_protocol::uia::CoordinatorRef;
    use harw_types::{ModelId, ProviderId};

    use super::*;
    use crate::uia_catalog::{PersonalUiaModelRoute, tests::test_record};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn thread(id: &str) -> TestResult<ThreadId> {
        Ok(ThreadId::try_from_str(id)?)
    }

    fn routed() -> TestResult<PersonalUiaRecord> {
        let mut record = test_record()?;
        record.model_route = Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("provider")?,
            model: ModelId::try_from_str("model")?,
        });
        Ok(record)
    }

    fn sibling(record: &PersonalUiaRecord) -> TestResult<PersonalUiaRecord> {
        let mut other = record.clone();
        other.instance.scope.user_id = "other".into();
        other.canonical_session = SessionId::try_from_str("other-chat")?;
        Ok(other)
    }

    fn live(record: &PersonalUiaRecord) -> AssistantInstanceRef {
        AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch: NonZeroU64::MIN,
            },
        }
    }

    fn catalog() -> TestResult<(tempfile::TempDir, PersonalUiaCatalog)> {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let catalog = PersonalUiaCatalog::open(root.path())?;
        Ok((root, catalog))
    }

    #[test]
    fn a_session_is_stable_and_differs_per_instance_and_thread() -> TestResult {
        let record = test_record()?;
        let first = ThreadKey::of(&record, &thread("thread-1")?)?;
        assert!(first == ThreadKey::of(&record, &thread("thread-1")?)?);
        assert!(first != ThreadKey::of(&record, &thread("thread-2")?)?);
        assert!(first != ThreadKey::of(&sibling(&record)?, &thread("thread-1")?)?);
        let mut moved = record.clone();
        moved.canonical_session = SessionId::try_from_str("another-chat")?;
        assert!(first != ThreadKey::of(&moved, &thread("thread-1")?)?);
        // A new configuration keeps its conversations.
        let mut changed = record.clone();
        changed.config_revision = changed.config_revision.saturating_add(1);
        assert!(first == ThreadKey::of(&changed, &thread("thread-1")?)?);
        for invalid in ["../thread", "a.b", "a b", &"t".repeat(97)] {
            assert!(ThreadKey::of(&record, &thread(invalid)?).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_the_exact_form_is_a_thread_session() -> TestResult {
        let record = test_record()?;
        let key = ThreadKey::of(&record, &thread("thread-1")?)?;
        let session = key.session();
        assert!(ThreadKey::from_session(&session) == Some(key));
        assert!(record.may_name_session(&session));
        assert!(record.may_name_session(&record.canonical_session));
        let digits = session
            .as_str()
            .strip_prefix(PREFIX)
            .ok_or("prefix")?
            .to_owned();
        for foreign in [
            digits.clone(),
            format!("{PREFIX}{}", &digits[1..]),
            format!("{PREFIX}{digits}0"),
            format!("{PREFIX}{}", "AB".repeat(32)),
            format!("{PREFIX}{}", "g".repeat(64)),
            "canonical-chat-2".to_owned(),
        ] {
            let foreign = SessionId::try_from_str(foreign)?;
            assert!(ThreadKey::from_session(&foreign).is_none());
            assert!(!record.may_name_session(&foreign));
        }
        Ok(())
    }

    #[test]
    fn a_reservation_repeats_under_the_shared_lock_and_keeps_its_owner() -> TestResult {
        let (_root, catalog) = catalog()?;
        let record = test_record()?;
        catalog.compare_and_set(None, &record)?;
        let id = thread("thread-1")?;
        assert!(catalog.thread_session(&record, &id)?.is_none());
        let held = catalog.try_read_lock()?;
        let session = catalog.reserve_thread_session(&record, &id)?;
        assert_eq!(catalog.reserve_thread_session(&record, &id)?, session);
        drop(held);
        assert_eq!(catalog.thread_session(&record, &id)?, Some(session.clone()));
        assert_eq!(catalog.ensure_thread_session(&live(&record), &id)?, session);
        let second = thread("thread-2")?;
        let exclusive = catalog.lock(true)?;
        // A reserved thread needs no lock, a new one waits for it.
        assert_eq!(catalog.ensure_thread_session(&live(&record), &id)?, session);
        assert!(matches!(
            catalog.ensure_thread_session(&live(&record), &second),
            Err(HostError::Busy(_))
        ));
        drop(exclusive);
        catalog.ensure_thread_session(&live(&record), &second)?;

        // The file of another owner is never taken over.
        let third = thread("thread-3")?;
        let taken = SessionOwner::of(
            ThreadKey::of(&record, &third)?.session(),
            &sibling(&record)?.instance,
        );
        catalog.write_entry(&taken.name(), &PersonalUiaCatalog::encode(&taken)?)?;
        assert!(catalog.thread_session(&record, &third).is_err());
        assert!(catalog.reserve_thread_session(&record, &third).is_err());
        assert!(!catalog.holds_session(&record, &taken.session)?);
        Ok(())
    }

    #[test]
    fn a_turn_needs_the_canonical_or_a_reserved_own_conversation() -> TestResult {
        let (_root, catalog) = catalog()?;
        let record = routed()?;
        let other = sibling(&record)?;
        catalog.compare_and_set(None, &record)?;
        catalog.compare_and_set(None, &other)?;
        let id = thread("thread-1")?;
        let reserved = catalog.reserve_thread_session(&record, &id)?;
        let foreign = catalog.reserve_thread_session(&other, &id)?;
        let unreserved = ThreadKey::of(&record, &thread("thread-2")?)?.session();
        let runs = |session: &SessionId| {
            catalog.with_current_turn(
                &live(&record),
                record.config_revision,
                session,
                &record.definition,
                record.model_route.as_ref().ok_or(HostError::Revoked)?,
                || Ok(()),
            )
        };
        assert!(runs(&record.canonical_session).is_ok());
        assert!(runs(&reserved).is_ok());
        for refused in [
            unreserved,
            foreign,
            other.canonical_session.clone(),
            SessionId::try_from_str("unknown-chat")?,
        ] {
            assert!(runs(&refused).is_err());
        }
        Ok(())
    }
}
