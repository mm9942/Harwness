//! Durable owner switch for new work of one instance. Conversation, running
//! work, outreach and the lifecycle of the whole instance are independent.
//! This is a sidecar on purpose: running cycles, a turn in flight and reminder
//! grants pin the exact catalog record and must survive a change here.

use std::{num::NonZeroU64, path::Path};

use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{PersonalUiaCatalog, PersonalUiaRecord, VERSION, avatar::scope};
use crate::HostError;

/// Revision zero denotes an instance whose owner never changed this state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PersonalUiaWorkIntake {
    pub revision: u64,
    pub paused: bool,
}

impl PersonalUiaWorkIntake {
    /// Build the same successor for preview and publication.
    ///
    /// # Errors
    /// Denies a no-op and refuses an exhausted revision.
    pub fn successor(self, paused: bool) -> Result<Self, HostError> {
        if self.paused == paused {
            return Err(HostError::Denied(
                "Personal UIA new work state is unchanged".into(),
            ));
        }
        Ok(Self {
            revision: self.revision.checked_add(1).ok_or(HostError::Revoked)?,
            paused,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    scope: ContentDigest,
    revision: u64,
    paused: bool,
}

fn file_name(scope: ContentDigest) -> String {
    format!(".work-{scope}")
}

impl PersonalUiaCatalog {
    /// Read without a lock. An admission must call this while it holds the
    /// catalog lock, inside `with_exact_records` or `with_current_delivery`.
    /// An absent file means the owner never paused new work.
    ///
    /// # Errors
    /// An untrusted, corrupt or foreign file is never reported as not paused.
    pub fn work_intake(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<PersonalUiaWorkIntake, HostError> {
        let expected = scope(record)?;
        let Some(stored) = self.read_private::<Stored>(Path::new(&file_name(expected)))? else {
            return Ok(PersonalUiaWorkIntake::default());
        };
        if stored.version != VERSION || stored.scope != expected || stored.revision == 0 {
            return Err(HostError::Revoked);
        }
        Ok(PersonalUiaWorkIntake {
            revision: stored.revision,
            paused: stored.paused,
        })
    }

    /// Gate for a new job, cycle or delegation. Reattaching to admitted work,
    /// observing it and conversation do not use this check. The locking
    /// requirement of [`Self::work_intake`] applies. The owner's background
    /// policy applies as well.
    ///
    /// # Errors
    /// Denies paused work and refuses an unreadable state.
    pub fn require_new_work(&self, record: &PersonalUiaRecord) -> Result<(), HostError> {
        if self.work_intake(record)?.paused {
            return Err(HostError::Denied("Personal UIA new work is paused".into()));
        }
        self.require_background(
            record,
            harw_protocol::uia::AssistantBackgroundMode::ApprovedWork,
        )
    }

    /// Caller holds the exact owner membership, coordinator and durable
    /// epoch. `local` is read from private receiver custody, never from a wire
    /// field. The catalog record and its revision stay unchanged.
    ///
    /// # Errors
    /// Refuses a busy catalog, a no-op, a stale state or record and lost
    /// custody. After an uncertain write, read the state instead of retrying.
    pub fn change_work_intake(
        &self,
        record: &PersonalUiaRecord,
        expected: PersonalUiaWorkIntake,
        paused: bool,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<PersonalUiaWorkIntake, HostError> {
        let next = expected.successor(paused)?;
        let lifecycle = &record.lifecycle;
        if !lifecycle.visible_at(epoch) || (lifecycle.host.is_some() && lifecycle.host != local) {
            return Err(HostError::Revoked);
        }
        let scope = scope(record)?;
        let bytes = Self::encode(&Stored {
            version: VERSION,
            scope,
            revision: next.revision,
            paused: next.paused,
        })?;
        let _lock = self.lock(true)?;
        if self.read(&record.instance)?.as_ref() != Some(record)
            || self.custody_guard.get().is_some_and(|guard| !guard(record))
            || self.work_intake(record)? != expected
        {
            return Err(HostError::Revoked);
        }
        // Resuming also writes the next revision. Removing the file would let
        // an old confirmation apply again.
        self.write_entry(&file_name(scope), &bytes)?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt as _,
    };

    use harw_types::{ModelId, ProviderId, SessionId};

    use super::*;
    use crate::uia_catalog::{LifecycleChange, PersonalUiaModelRoute, tests::test_record};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const EPOCH: NonZeroU64 = NonZeroU64::MIN;
    const NEVER: PersonalUiaWorkIntake = PersonalUiaWorkIntake {
        revision: 0,
        paused: false,
    };

    fn setup() -> TestResult<(tempfile::TempDir, PersonalUiaCatalog, PersonalUiaRecord)> {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let catalog = PersonalUiaCatalog::open(dir.path())?;
        let mut record = test_record()?;
        record.model_route = Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("local")?,
            model: ModelId::try_from_str("model")?,
        });
        catalog.compare_and_set(None, &record)?;
        Ok((dir, catalog, record))
    }

    #[test]
    fn a_durable_pause_keeps_the_exact_record_and_conversation() -> TestResult {
        let (dir, catalog, record) = setup()?;
        assert_eq!(catalog.work_intake(&record)?, NEVER);
        catalog.require_new_work(&record)?;
        let entry = dir
            .path()
            .join(PersonalUiaCatalog::record_name(&record.instance)?);
        let bytes = fs::read(&entry)?;
        let paused = catalog.change_work_intake(&record, NEVER, true, EPOCH, None)?;
        assert_eq!((paused.revision, paused.paused), (1, true));

        let reopened = PersonalUiaCatalog::open(dir.path())?;
        assert_eq!(reopened.work_intake(&record)?, paused);
        assert!(matches!(
            reopened.require_new_work(&record),
            Err(HostError::Denied(_))
        ));
        assert_eq!(fs::read(&entry)?, bytes);
        assert!(reopened.read(&record.instance)?.as_ref() == Some(&record));
        assert!(reopened.current_turn_route(&record));
        reopened.with_exact_records(&[&record], || {
            assert!(reopened.require_new_work(&record).is_err());
            Ok(())
        })?;

        let resumed = reopened.change_work_intake(&record, paused, false, EPOCH, None)?;
        assert_eq!((resumed.revision, resumed.paused), (2, false));
        catalog.require_new_work(&record)?;
        assert_eq!(fs::read(&entry)?, bytes);
        Ok(())
    }

    #[test]
    fn a_no_op_or_replayed_change_is_refused() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let change =
            |expected, paused| catalog.change_work_intake(&record, expected, paused, EPOCH, None);
        assert!(matches!(change(NEVER, false), Err(HostError::Denied(_))));
        let paused = change(NEVER, true)?;
        assert!(matches!(change(paused, true), Err(HostError::Denied(_))));
        assert!(matches!(change(NEVER, true), Err(HostError::Revoked)));
        let resumed = change(paused, false)?;
        assert!(matches!(change(NEVER, true), Err(HostError::Revoked)));
        assert!(matches!(change(paused, false), Err(HostError::Revoked)));
        assert_eq!(catalog.work_intake(&record)?, resumed);
        let exhausted = PersonalUiaWorkIntake {
            revision: u64::MAX,
            paused: false,
        };
        assert!(matches!(exhausted.successor(true), Err(HostError::Revoked)));
        Ok(())
    }

    #[test]
    fn whole_instance_transitions_neither_clear_nor_set_the_work_state() -> TestResult {
        let (_dir, catalog, original) = setup()?;
        let held = catalog.change_work_intake(&original, NEVER, true, EPOCH, None)?;
        let stopped = catalog.change_lifecycle(&original, LifecycleChange::Pause, EPOCH, None)?;
        assert_eq!(catalog.work_intake(&stopped)?, held);
        // The previous record revision can no longer authorize a change.
        assert!(matches!(
            catalog.change_work_intake(&original, held, false, EPOCH, None),
            Err(HostError::Revoked)
        ));
        let open = catalog.change_work_intake(&stopped, held, false, EPOCH, None)?;
        let held = catalog.change_work_intake(&stopped, open, true, EPOCH, None)?;
        let active = catalog.change_lifecycle(&stopped, LifecycleChange::Resume, EPOCH, None)?;
        assert!(active.is_active() && catalog.current_turn_route(&active));
        assert_eq!(catalog.work_intake(&active)?, held);
        assert!(catalog.require_new_work(&active).is_err());

        let stopped = catalog.change_lifecycle(&active, LifecycleChange::Pause, EPOCH, None)?;
        let retired = catalog.change_lifecycle(&stopped, LifecycleChange::Retire, EPOCH, None)?;
        assert!(matches!(
            catalog.change_work_intake(&retired, held, false, EPOCH, None),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn a_current_admission_excludes_a_concurrent_change() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let admission = catalog.try_read_lock()?;
        assert!(matches!(
            catalog.change_work_intake(&record, NEVER, true, EPOCH, None),
            Err(HostError::Busy(_))
        ));
        assert_eq!(catalog.work_intake(&record)?, NEVER);
        drop(admission);
        catalog.change_work_intake(&record, NEVER, true, EPOCH, None)?;
        Ok(())
    }

    #[test]
    fn another_instance_keeps_its_own_state() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let mut other = record.clone();
        other.instance.scope.user_id = "other".into();
        other.canonical_session = SessionId::try_from_str("other-chat")?;
        catalog.compare_and_set(None, &other)?;
        catalog.change_work_intake(&record, NEVER, true, EPOCH, None)?;
        assert!(catalog.require_new_work(&record).is_err());
        assert_eq!(catalog.work_intake(&other)?, NEVER);
        catalog.require_new_work(&other)?;
        Ok(())
    }

    #[test]
    fn an_untrusted_state_refuses_new_work_but_not_the_record() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let scope = scope(&record)?;
        let name = file_name(scope);
        let stored = |version, scope, revision| {
            PersonalUiaCatalog::encode(&Stored {
                version,
                scope,
                revision,
                paused: false,
            })
        };
        for bytes in [
            b"not a work state".to_vec(),
            stored(VERSION + 1, scope, 1)?,
            stored(VERSION, ContentDigest::of(b"foreign"), 1)?,
            stored(VERSION, scope, 0)?,
        ] {
            catalog.write_entry(&name, &bytes)?;
            assert!(catalog.work_intake(&record).is_err());
            assert!(catalog.require_new_work(&record).is_err());
            assert!(
                catalog
                    .change_work_intake(&record, NEVER, true, EPOCH, None)
                    .is_err()
            );
            assert!(catalog.read(&record.instance)?.as_ref() == Some(&record));
            assert!(catalog.current_turn_route(&record));
        }
        // An unreadable work state must not block the whole-instance switch.
        catalog.change_lifecycle(&record, LifecycleChange::Pause, EPOCH, None)?;
        Ok(())
    }
}
