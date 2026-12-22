//! Durable owner policy for the background work of one instance. Like the
//! work switch it is a sidecar, because running cycles, a turn in flight and
//! reminder grants pin the exact catalog record. A policy only narrows. It
//! never replaces a grant, enrollment, approval or claim.

use std::{
    fs::{File, TryLockError},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_protocol::uia::{AssistantBackgroundMode, AssistantPolicySettings, AssistantResearchMode};
use harw_types::{ContentDigest, SessionId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{PersonalUiaCatalog, PersonalUiaRecord, VERSION, avatar::scope};
use crate::HostError;

/// Lists at their bounds do not fit into the limit of a catalog record.
const MAX_POLICY_BYTES: usize = 64 * 1024;
const MAX_ZONE_BYTES: usize = 96;

/// Revision zero denotes an instance whose owner never set a policy.
#[derive(Clone, PartialEq, Eq)]
pub struct PersonalUiaPolicy {
    pub revision: u64,
    pub paused: bool,
    pub settings: AssistantPolicySettings,
    /// IANA zone of the daily limits. None leaves the choice to the host.
    pub zone: Option<String>,
}

impl Default for PersonalUiaPolicy {
    /// The behaviour of an installation without a policy.
    fn default() -> Self {
        Self {
            revision: 0,
            paused: false,
            settings: AssistantPolicySettings {
                background: AssistantBackgroundMode::ApprovedWork,
                memory_capture: true,
                research: AssistantResearchMode::Authorized,
                topics: None,
                sources: None,
                projects: None,
                sessions: None,
                budget: Default::default(),
                retention: Default::default(),
                quiet_notices: Vec::new(),
            },
            zone: None,
        }
    }
}

impl PersonalUiaPolicy {
    fn validate(&self) -> Result<(), HostError> {
        let zone = self.zone.as_ref().is_none_or(|zone| {
            (1..=MAX_ZONE_BYTES).contains(&zone.len())
                && zone
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'+' | b'-'))
        });
        if self.revision == 0 || !zone || self.settings.validate().is_err() {
            return Err(HostError::Protocol("invalid personal UIA policy".into()));
        }
        Ok(())
    }

    /// Whether this policy admits background work which needs `need`.
    #[must_use]
    pub fn runs(&self, need: AssistantBackgroundMode) -> bool {
        let empty = self.settings.projects.as_ref().is_some_and(Vec::is_empty)
            || self.settings.sessions.as_ref().is_some_and(Vec::is_empty);
        !self.paused
            && rank(self.settings.background) >= rank(need)
            && (need != AssistantBackgroundMode::ApprovedWork || !empty)
    }

    /// Whether the project and session lists admit this start. A list refuses
    /// an identity which the caller cannot name.
    #[must_use]
    pub fn covers(&self, scope: PolicyScope<'_>) -> bool {
        let project = self
            .settings
            .projects
            .as_ref()
            .is_none_or(|list| scope.project.is_some_and(|id| list.iter().any(|p| p == id)));
        let session = self
            .settings
            .sessions
            .as_ref()
            .is_none_or(|list| scope.session.is_some_and(|id| list.contains(id)));
        project && session
    }
}

/// Off admits less than Observe, and Observe less than ApprovedWork.
const fn rank(mode: AssistantBackgroundMode) -> u8 {
    match mode {
        AssistantBackgroundMode::Off => 0,
        AssistantBackgroundMode::Observe => 1,
        AssistantBackgroundMode::ApprovedWork => 2,
    }
}

/// Known identity of a start. None = the caller cannot name it.
#[derive(Clone, Copy, Default)]
pub struct PolicyScope<'a> {
    pub project: Option<&'a str>,
    pub session: Option<&'a SessionId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    scope: ContentDigest,
    revision: u64,
    paused: bool,
    settings: AssistantPolicySettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zone: Option<String>,
}

fn file_name(scope: ContentDigest) -> String {
    format!(".policy-{scope}")
}

fn lock_name(scope: ContentDigest) -> String {
    format!(".policy-{scope}.lock")
}

fn denied() -> HostError {
    HostError::Denied("Personal UIA policy does not allow this background work".into())
}

impl PersonalUiaCatalog {
    /// Read without a lock. An admission must call this while it holds the
    /// catalog lock, inside `with_exact_records` or `with_current_delivery`.
    /// An absent file means the owner never set a policy.
    ///
    /// # Errors
    /// An untrusted, corrupt or foreign file is never reported as the default.
    pub fn policy(&self, record: &PersonalUiaRecord) -> Result<PersonalUiaPolicy, HostError> {
        let expected = scope(record)?;
        let name = file_name(expected);
        let Some(stored) =
            self.read_private_within::<Stored>(Path::new(&name), MAX_POLICY_BYTES)?
        else {
            return Ok(PersonalUiaPolicy::default());
        };
        let policy = PersonalUiaPolicy {
            revision: stored.revision,
            paused: stored.paused,
            settings: stored.settings,
            zone: stored.zone,
        };
        if stored.version != VERSION || stored.scope != expected || policy.validate().is_err() {
            return Err(HostError::Revoked);
        }
        Ok(policy)
    }

    /// Gate for background work. Conversation, reading, cancelling and a
    /// requested reminder do not use this check. The locking requirement of
    /// [`Self::policy`] applies.
    ///
    /// # Errors
    /// Denies paused work and a mode below `need`, and refuses an unreadable
    /// policy.
    pub fn require_background(
        &self,
        record: &PersonalUiaRecord,
        need: AssistantBackgroundMode,
    ) -> Result<(), HostError> {
        self.policy(record)?
            .runs(need)
            .then_some(())
            .ok_or_else(denied)
    }

    /// Gate for a new job, cycle or delegation in a known project and session.
    ///
    /// # Errors
    /// As [`Self::require_background`], and denies a start outside the lists.
    pub fn require_work_in(
        &self,
        record: &PersonalUiaRecord,
        scope: PolicyScope<'_>,
    ) -> Result<(), HostError> {
        let policy = self.policy(record)?;
        (policy.runs(AssistantBackgroundMode::ApprovedWork) && policy.covers(scope))
            .then_some(())
            .ok_or_else(denied)
    }

    /// Caller holds the exact owner membership, coordinator, durable epoch and
    /// the catalog lock on this record. `local` is read from private receiver
    /// custody, never from a wire field. The catalog record stays unchanged.
    ///
    /// # Errors
    /// Refuses a concurrent change, a stale state or record, an invalid
    /// policy and lost custody. After an uncertain write, read the policy
    /// instead of retrying.
    pub fn change_policy(
        &self,
        record: &PersonalUiaRecord,
        expected: u64,
        next: PersonalUiaPolicy,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<PersonalUiaPolicy, HostError> {
        next.validate()?;
        if expected.checked_add(1) != Some(next.revision) {
            return Err(HostError::Revoked);
        }
        let _lock = self.lock_policy(record, epoch, local)?;
        if self.policy(record)?.revision != expected {
            return Err(HostError::Revoked);
        }
        self.write_policy(record, next)
    }

    /// Pause without a known revision, so an older view can still stop work.
    /// None means the policy is already paused. The caller requirements of
    /// [`Self::change_policy`] apply.
    ///
    /// # Errors
    /// Refuses an unreadable policy, which already stops background work.
    pub fn pause_policy(
        &self,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<Option<PersonalUiaPolicy>, HostError> {
        if self.policy(record)?.paused {
            return Ok(None);
        }
        let _lock = self.lock_policy(record, epoch, local)?;
        let mut next = self.policy(record)?;
        if next.paused {
            return Ok(None);
        }
        next.revision = next.revision.checked_add(1).ok_or(HostError::Revoked)?;
        next.paused = true;
        self.write_policy(record, next).map(Some)
    }

    /// Replace an unreadable policy after a local confirmation. The defaults
    /// apply again, but paused, so no work starts before the owner resumes.
    /// The revision follows the clock, because the previous one is unknown.
    /// The caller requirements of [`Self::change_policy`] apply.
    ///
    /// # Errors
    /// Refuses a readable policy.
    pub fn reset_policy(
        &self,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<PersonalUiaPolicy, HostError> {
        let _lock = self.lock_policy(record, epoch, local)?;
        if self.policy(record).is_ok() {
            return Err(HostError::Denied(
                "Personal UIA policy is readable and needs no reset".into(),
            ));
        }
        let now = u64::try_from(Timestamp::now().as_second()).unwrap_or(1);
        self.write_policy(
            record,
            PersonalUiaPolicy {
                revision: now.max(1),
                paused: true,
                ..PersonalUiaPolicy::default()
            },
        )
    }

    /// The host may already hold the catalog lock for this request, so a
    /// change has its own lock. Only a change creates the lock file.
    fn lock_policy(
        &self,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<File, HostError> {
        let lifecycle = &record.lifecycle;
        if !lifecycle.visible_at(epoch) || (lifecycle.host.is_some() && lifecycle.host != local) {
            return Err(HostError::Revoked);
        }
        let name = lock_name(scope(record)?);
        let (fd, name) = (self.directory.as_fd(), Path::new(&name));
        let lock = open_beneath(
            fd,
            name,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => HostError::Busy("personal UIA policy in use".into()),
            TryLockError::Error(error) => HostError::from(error),
        })?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(fd, name, &lock)? {
            return Err(HostError::Storage(
                "personal UIA policy lock changed".into(),
            ));
        }
        if self.read(&record.instance)?.as_ref() != Some(record)
            || self.custody_guard.get().is_some_and(|guard| !guard(record))
        {
            return Err(HostError::Revoked);
        }
        Ok(lock)
    }

    fn write_policy(
        &self,
        record: &PersonalUiaRecord,
        next: PersonalUiaPolicy,
    ) -> Result<PersonalUiaPolicy, HostError> {
        next.validate()?;
        let scope = scope(record)?;
        let stored = Stored {
            version: VERSION,
            scope,
            revision: next.revision,
            paused: next.paused,
            settings: next.settings,
            zone: next.zone,
        };
        let bytes = Self::encode_within(&stored, MAX_POLICY_BYTES)?;
        self.write_entry(&file_name(scope), &bytes)?;
        Ok(PersonalUiaPolicy {
            revision: stored.revision,
            paused: stored.paused,
            settings: stored.settings,
            zone: stored.zone,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt as _,
    };

    use AssistantBackgroundMode::{ApprovedWork, Observe, Off};
    use harw_protocol::uia::{
        AssistantNoticeKind, AssistantPolicyBudget, AssistantPolicyRetention,
    };
    use harw_types::{ModelId, ProviderId};

    use super::*;
    use crate::uia_catalog::{PersonalUiaModelRoute, tests::test_record};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const EPOCH: NonZeroU64 = NonZeroU64::MIN;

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

    fn with(change: impl FnOnce(&mut PersonalUiaPolicy)) -> PersonalUiaPolicy {
        let mut policy = PersonalUiaPolicy {
            revision: 1,
            ..PersonalUiaPolicy::default()
        };
        change(&mut policy);
        policy
    }

    #[test]
    fn an_absent_policy_admits_everything_and_creates_nothing() -> TestResult {
        let (dir, catalog, record) = setup()?;
        let before = fs::read_dir(dir.path())?.count();
        assert!(catalog.policy(&record)? == PersonalUiaPolicy::default());
        for need in [Observe, ApprovedWork] {
            catalog.require_background(&record, need)?;
        }
        catalog.require_work_in(&record, PolicyScope::default())?;
        assert_eq!(fs::read_dir(dir.path())?.count(), before);
        Ok(())
    }

    #[test]
    fn a_pause_is_idempotent_durable_and_keeps_the_exact_record() -> TestResult {
        let (dir, catalog, record) = setup()?;
        let entry = dir
            .path()
            .join(PersonalUiaCatalog::record_name(&record.instance)?);
        let bytes = fs::read(&entry)?;
        // The host holds its catalog lock for a remote change.
        let paused = catalog.with_exact_records(&[&record], || {
            catalog.pause_policy(&record, EPOCH, None)
        })?;
        let paused = paused.ok_or("not paused")?;
        assert_eq!((paused.revision, paused.paused), (1, true));
        assert!(catalog.pause_policy(&record, EPOCH, None)?.is_none());

        let reopened = PersonalUiaCatalog::open(dir.path())?;
        assert!(reopened.policy(&record)? == paused);
        assert!(matches!(
            reopened.require_background(&record, Observe),
            Err(HostError::Denied(_))
        ));
        assert_eq!(fs::read(&entry)?, bytes);
        assert!(reopened.current_turn_route(&record));
        // Both owner switches stay independent.
        reopened.require_new_work(&record)?;
        Ok(())
    }

    #[test]
    fn a_change_needs_the_exact_revision_and_is_never_applied_twice() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let change = |expected, next| {
            catalog.with_exact_records(&[&record], || {
                catalog.change_policy(&record, expected, next, EPOCH, None)
            })
        };
        let first = with(|policy| policy.settings.background = Observe);
        assert!(change(0, first.clone())? == first);
        assert!(matches!(
            change(0, first.clone()),
            Err(HostError::Revoked)
        ));
        assert!(matches!(change(1, first), Err(HostError::Revoked)));
        let second = with(|policy| policy.revision = 2);
        assert!(change(1, second.clone())? == second);
        assert!(change(u64::MAX, with(|policy| policy.revision = 0)).is_err());
        let foreign = Some(ContentDigest::of(b"host"));
        let mut moved = record.clone();
        moved.lifecycle.host = foreign;
        assert!(matches!(
            catalog.pause_policy(&moved, EPOCH, None),
            Err(HostError::Revoked)
        ));
        assert!(catalog.policy(&record)? == second);
        Ok(())
    }

    #[test]
    fn a_damaged_policy_stops_background_work_and_only_a_reset_replaces_it() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let scope = scope(&record)?;
        let name = file_name(scope);
        assert!(catalog.reset_policy(&record, EPOCH, None).is_err());
        let stored = |version, scope, revision| {
            let policy = PersonalUiaPolicy::default();
            PersonalUiaCatalog::encode(&Stored {
                version,
                scope,
                revision,
                paused: false,
                settings: policy.settings,
                zone: None,
            })
        };
        let mut oversized = stored(VERSION, scope, 1)?;
        oversized.resize(MAX_POLICY_BYTES + 1, b' ');
        for bytes in [
            b"not a policy".to_vec(),
            stored(VERSION + 1, scope, 1)?,
            stored(VERSION, ContentDigest::of(b"foreign"), 1)?,
            stored(VERSION, scope, 0)?,
            oversized,
        ] {
            catalog.write_entry(&name, &bytes)?;
            assert!(catalog.policy(&record).is_err());
            assert!(catalog.require_background(&record, Observe).is_err());
            assert!(
                catalog
                    .require_work_in(&record, PolicyScope::default())
                    .is_err()
            );
            assert!(catalog.pause_policy(&record, EPOCH, None).is_err());
            assert!(
                catalog
                    .change_policy(&record, 0, with(|_| {}), EPOCH, None)
                    .is_err()
            );
            assert!(catalog.current_turn_route(&record));
        }
        let reset = catalog.reset_policy(&record, EPOCH, None)?;
        assert!(reset.paused && reset.revision > 1);
        assert!(catalog.policy(&record)? == reset);
        Ok(())
    }

    #[test]
    fn a_policy_at_its_bounds_survives_a_round_trip() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let rows = |count: usize, length: usize| -> Vec<String> {
            (0..count)
                .map(|index| format!("{index:0>length$}"))
                .collect()
        };
        let sessions = rows(32, 128)
            .iter()
            .map(|id| SessionId::try_from_str(id))
            .collect::<Result<Vec<_>, _>>()?;
        let full = with(|policy| {
            policy.zone = Some("America/Argentina/ComodRivadavia".into());
            policy.settings.topics = Some(rows(32, 64));
            policy.settings.sources = Some(rows(32, 253));
            policy.settings.projects = Some(rows(16, 192));
            policy.settings.sessions = Some(sessions);
            policy.settings.budget = AssistantPolicyBudget {
                model_calls: Some(u32::MAX),
                tokens: Some(u64::MAX),
                cost_micro_usd: Some(u64::MAX),
                wall_seconds: Some(u64::MAX),
                web_requests: Some(u32::MAX),
                wakes: Some(u32::MAX),
                concurrent: Some(u16::MAX),
            };
            policy.settings.retention = AssistantPolicyRetention {
                memory_days: Some(3650),
                research_days: Some(3650),
                notice_days: Some(3650),
            };
            policy.settings.quiet_notices =
                vec![AssistantNoticeKind::Reminder, AssistantNoticeKind::Research];
        });
        let applied = catalog.change_policy(&record, 0, full.clone(), EPOCH, None)?;
        assert!(applied == full && catalog.policy(&record)? == full);
        let invalid = with(|policy| {
            policy.revision = 2;
            policy.zone = Some("not a zone".into());
        });
        assert!(
            catalog
                .change_policy(&record, 1, invalid, EPOCH, None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn mode_project_and_session_each_narrow_a_start() -> TestResult {
        for (mode, observe, work) in [
            (Off, false, false),
            (Observe, true, false),
            (ApprovedWork, true, true),
        ] {
            let policy = with(|policy| policy.settings.background = mode);
            assert_eq!(policy.runs(Observe), observe);
            assert_eq!(policy.runs(ApprovedWork), work);
        }
        let (own, other) = (
            SessionId::try_from_str("own")?,
            SessionId::try_from_str("other")?,
        );
        let scope = |project, session| PolicyScope { project, session };
        let listed = with(|policy| {
            policy.settings.projects = Some(vec!["project-a".into()]);
            policy.settings.sessions = Some(vec![own.clone()]);
        });
        assert!(listed.covers(scope(Some("project-a"), Some(&own))));
        for refused in [
            scope(Some("project-b"), Some(&own)),
            scope(Some("project-a"), Some(&other)),
            scope(None, Some(&own)),
            scope(Some("project-a"), None),
        ] {
            assert!(!listed.covers(refused));
        }
        let none = with(|policy| policy.settings.projects = Some(Vec::new()));
        assert!(none.runs(Observe) && !none.runs(ApprovedWork));
        Ok(())
    }

    #[test]
    fn a_concurrent_change_is_busy() -> TestResult {
        let (_dir, catalog, record) = setup()?;
        let held = catalog.lock_policy(&record, EPOCH, None)?;
        assert!(matches!(
            catalog.pause_policy(&record, EPOCH, None),
            Err(HostError::Busy(_))
        ));
        drop(held);
        assert!(catalog.pause_policy(&record, EPOCH, None)?.is_some());
        Ok(())
    }
}
