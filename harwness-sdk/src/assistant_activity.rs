//! One exact Assistant background-work observation on a selected Onion route.

use std::{
    num::{NonZeroU32, NonZeroU64},
    sync::{Mutex, Weak},
};

use harw_protocol::uia::{
    AssistantCycleResult as WireResult, AssistantInstanceRef, AssistantJobState as WireState,
    AssistantJobStatusReply, AssistantJobStatusRequest, AssistantWorkDriverStatusReply,
    AssistantWorkDriverStatusRequest,
};

use crate::{PersonalUiaSelection, RemoteCallErrorKind, SdkError};

/// Maximum document size for importing an Owner-issued activity reference.
pub const MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES: usize = 4096;

/// One existing trigger occurrence on an explicitly selected Personal UIA.
///
/// Import binds the reference to the current in-process selection. It confers
/// no authority. The pinned coordinator checks the enrolled device's separate
/// ObserveActivity grant for every read and before releasing the reply.
pub struct AssistantActivityReference {
    request: AssistantJobStatusRequest,
    binding: ActivityBinding<AssistantJobStatusReply>,
}

/// Selector for one WorkDriver admission, bound to the importing selection.
/// The coordinator checks the observing device independently on every visit.
pub struct AssistantWorkDriverReference {
    request: AssistantWorkDriverStatusRequest,
    binding: ActivityBinding<AssistantWorkDriverStatusReply>,
}

/// Redacted state for a reviewed WorkDriver job. The work description,
/// candidate output and private worker logs stay at the coordinator.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AssistantWorkDriverStatus {
    /// Revision of the authoritative job row.
    pub job_revision: u64,
    /// Zero before the first claim, one after the single allowed attempt.
    pub attempt_epoch: u64,
    /// Current execution state.
    pub state: AssistantActivityState,
    /// RFC 3339 update time at the coordinator.
    pub updated_at: String,
}

struct ActivityBinding<R> {
    selection: Weak<()>,
    observation: Mutex<Observation<R>>,
}

enum Observation<R> {
    Initial,
    Observed(Box<R>),
    Retired,
}

impl<R> ActivityBinding<R> {
    fn new(selection: &PersonalUiaSelection) -> Self {
        Self {
            selection: selection.receipt_selection().generation(),
            observation: Mutex::new(Observation::Initial),
        }
    }

    fn check(
        &self,
        selection: &PersonalUiaSelection,
        instance: &AssistantInstanceRef,
        revision: NonZeroU64,
    ) -> crate::Result<()> {
        if !selection
            .receipt_selection()
            .matches_generation(&self.selection)
            || matches!(
                *self.observation.lock().map_err(|_| denied())?,
                Observation::Retired
            )
        {
            return Err(denied());
        }
        check_selection(selection, instance, revision)
    }

    fn retire(&self) {
        if let Ok(mut observation) = self.observation.lock() {
            *observation = Observation::Retired;
        }
    }

    fn remember(&self, reply: R, follows: fn(&R, &R) -> bool) -> crate::Result<()> {
        let mut observation = self.observation.lock().map_err(|_| denied())?;
        match &*observation {
            Observation::Retired => return Err(denied()),
            Observation::Observed(previous) if !follows(&reply, previous) => {
                return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
            }
            Observation::Initial | Observation::Observed(_) => {}
        }
        *observation = Observation::Observed(Box::new(reply));
        Ok(())
    }
}

/// Current state of the exact selected occurrence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AssistantActivityState {
    /// Awaiting its trigger or admission.
    Pending,
    /// Eligible to run.
    Ready,
    /// An admitted attempt is running.
    Running,
    /// The worker no longer has a current lease. No outcome is confirmed.
    OutcomeUnknown,
    /// Progress requires resolution of an outstanding condition.
    Blocked,
    /// The work attempt finished successfully.
    Completed,
    /// The work attempt failed.
    Failed,
    /// The work attempt exhausted its time budget.
    TimedOut,
    /// The work was cancelled.
    Cancelled,
}

/// Redacted evidence from a completed read-only cycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AssistantActivityResult {
    /// Exact attempt epoch that produced this evidence.
    pub attempt_epoch: NonZeroU64,
    /// Sequence within the attempt's result history.
    pub sequence: NonZeroU64,
    /// Number of verified completion criteria.
    pub verified_criteria: NonZeroU32,
    /// The owner still needs to accept the result.
    pub requires_owner_acceptance: bool,
}

/// A verified read of one existing job. Lease expiry may change a running
/// observation to an unknown outcome without changing the job revision.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AssistantActivityStatus {
    /// Controller revision of the observed job state.
    pub job_revision: u64,
    /// Current execution state.
    pub state: AssistantActivityState,
    /// Coordinator's reported update time, formatted as RFC 3339.
    pub updated_at: String,
    /// Redacted verified result, when reported for a completed cycle.
    pub result: Option<AssistantActivityResult>,
}

impl PersonalUiaSelection {
    /// Import the bounded JSON activity selector issued by the Owner for the
    /// exact current instance, coordinator epoch and configuration revision.
    ///
    /// An imported reference is local to this selection. Another authorized
    /// device can import the same document under its own verified selection.
    /// After a different configuration, restart or withdrawal, make a fresh
    /// authorized selection and import the current Owner-issued reference.
    ///
    /// # Errors
    /// Refuses invalid, oversized or mismatched documents and unset selections.
    pub fn import_activity(&self, document: &[u8]) -> crate::Result<AssistantActivityReference> {
        let invalid = || SdkError::invalid("assistant.activity", "invalid activity reference");
        if document.len() > MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES {
            return Err(invalid());
        }
        let request: AssistantJobStatusRequest =
            serde_json::from_slice(document).map_err(|_| invalid())?;
        request.validate().map_err(|_| invalid())?;
        check_selection(self, &request.instance, request.config_revision)?;
        Ok(AssistantActivityReference {
            request,
            binding: ActivityBinding::new(self),
        })
    }

    /// Import the exact WorkDriver reference from the Owner's `uia work` export.
    /// Importing on a second device requires its own current selection and grant.
    ///
    /// # Errors
    /// Refuses oversized or malformed references, Intent Cycles, unselected
    /// identities, coordinator changes and stale configuration revisions.
    pub fn import_work_driver(
        &self,
        document: &[u8],
    ) -> crate::Result<AssistantWorkDriverReference> {
        let request =
            AssistantWorkDriverStatusRequest::decode_document(document).map_err(|_| {
                SdkError::invalid("assistant.work_driver", "invalid WorkDriver reference")
            })?;
        check_selection(self, &request.instance, request.config_revision)?;
        Ok(AssistantWorkDriverReference {
            request,
            binding: ActivityBinding::new(self),
        })
    }
}

impl AssistantWorkDriverReference {
    /// Opaque ID issued for the reviewed job.
    #[must_use]
    pub fn work_id(&self) -> &str {
        self.request.work_id.as_str()
    }

    pub(crate) fn request(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantWorkDriverStatusRequest> {
        self.binding.check(
            selection,
            &self.request.instance,
            self.request.config_revision,
        )?;
        Ok(self.request.clone())
    }

    pub(crate) fn retire(&self) {
        self.binding.retire();
    }

    pub(crate) fn observe(
        &self,
        reply: AssistantWorkDriverStatusReply,
    ) -> crate::Result<AssistantWorkDriverStatus> {
        reply
            .validate_for(&self.request)
            .map_err(|_| SdkError::RemoteCall(RemoteCallErrorKind::Protocol))?;
        let status = AssistantWorkDriverStatus {
            job_revision: reply.job_revision,
            attempt_epoch: reply.attempt_epoch,
            state: activity_state(reply.state),
            updated_at: reply.updated_at.to_string(),
        };
        self.binding
            .remember(reply, AssistantWorkDriverStatusReply::follows)?;
        Ok(status)
    }
}

impl AssistantActivityReference {
    /// Opaque ID of the trigger named by the Owner-issued reference.
    #[must_use]
    pub fn trigger_id(&self) -> &str {
        self.request.trigger_id.as_str()
    }

    /// Opaque ID of the existing work occurrence.
    #[must_use]
    pub fn work_id(&self) -> &str {
        self.request.work_id.as_str()
    }

    pub(crate) fn request(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantJobStatusRequest> {
        self.binding.check(
            selection,
            &self.request.instance,
            self.request.config_revision,
        )?;
        Ok(self.request.clone())
    }

    pub(crate) fn retire(&self) {
        self.binding.retire();
    }

    pub(crate) fn observe(
        &self,
        reply: AssistantJobStatusReply,
    ) -> crate::Result<AssistantActivityStatus> {
        let invalid = || SdkError::RemoteCall(RemoteCallErrorKind::Protocol);
        reply.validate_for(&self.request).map_err(|_| invalid())?;
        let next = AssistantActivityStatus {
            job_revision: reply.job_revision,
            state: activity_state(reply.state),
            updated_at: reply.updated_at.to_string(),
            result: reply.result.map(
                |WireResult {
                     attempt_epoch,
                     sequence,
                     verified_criteria,
                     requires_owner_acceptance,
                 }| {
                    AssistantActivityResult {
                        attempt_epoch,
                        sequence,
                        verified_criteria,
                        requires_owner_acceptance,
                    }
                },
            ),
        };
        self.binding
            .remember(reply, AssistantJobStatusReply::follows)?;
        Ok(next)
    }
}

fn activity_state(state: WireState) -> AssistantActivityState {
    match state {
        WireState::Pending => AssistantActivityState::Pending,
        WireState::Ready => AssistantActivityState::Ready,
        WireState::Running => AssistantActivityState::Running,
        WireState::OutcomeUnknown => AssistantActivityState::OutcomeUnknown,
        WireState::Blocked => AssistantActivityState::Blocked,
        WireState::Completed => AssistantActivityState::Completed,
        WireState::Failed => AssistantActivityState::Failed,
        WireState::TimedOut => AssistantActivityState::TimedOut,
        WireState::Cancelled => AssistantActivityState::Cancelled,
    }
}

fn check_selection(
    selection: &PersonalUiaSelection,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
) -> crate::Result<()> {
    let selected = selection.presentation().ok_or_else(denied)?;
    if &selected.instance != instance || selected.config_revision != revision {
        return Err(denied());
    }
    Ok(())
}

fn denied() -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AssistantPresentationSnapshot, PersonalUiaUpdate};
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn fixture() -> TestResult<(PersonalUiaSelection, Vec<u8>)> {
        let instance = json!({
            "key": {
                "scope": {
                    "issuer": "fixture-issuer",
                    "issuer_key_fingerprint": vec![1u8; 32],
                    "tenant": "fixture-tenant",
                    "user_id": "fixture-owner",
                },
                "instance_id": "fixture-assistant",
            },
            "coordinator": {
                "node": "fixture-coordinator",
                "key_fingerprint": vec![2u8; 32],
                "epoch": 1,
            },
        });
        let snapshot: AssistantPresentationSnapshot = serde_json::from_value(json!({
            "instance": instance,
            "display_name": "Fixture",
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1,
            "availability": "available",
            "last_verified_unix": 1,
            "capabilities": ["discover"],
        }))?;
        let document = serde_json::to_vec(&json!({
            "instance": snapshot.instance,
            "config_revision": 1,
            "trigger_id": "fixture-trigger",
            "work_id": "fixture-work",
        }))?;
        let mut selection = PersonalUiaSelection::default();
        selection.select(snapshot)?;
        Ok((selection, document))
    }

    #[test]
    fn work_driver_reference_is_bound_to_an_independent_current_selection() -> TestResult {
        let (mut owner, cycle) = fixture()?;
        let (other, _) = fixture()?;
        let selected = owner.presentation().ok_or("selection missing")?;
        let mut wire = json!({
            "version": 1, "instance": selected.instance, "config_revision": 1,
            "work_id": "work-driver", "admission": "15".repeat(32),
        });
        let document = serde_json::to_vec(&wire)?;
        let first = owner.import_work_driver(&document)?;
        let second = other.import_work_driver(&document)?;
        assert_eq!(first.work_id(), "work-driver");
        assert!(first.request(&other).is_err());
        assert!(second.request(&owner).is_err());
        assert!(owner.import_activity(&document).is_err());
        assert!(owner.import_work_driver(&cycle).is_err());
        wire["state"] = json!("completed");
        assert!(
            owner
                .import_work_driver(&serde_json::to_vec(&wire)?)
                .is_err()
        );
        wire.as_object_mut().ok_or("fixture")?.remove("state");
        wire["config_revision"] = json!(2);
        assert!(
            owner
                .import_work_driver(&serde_json::to_vec(&wire)?)
                .is_err()
        );
        wire["config_revision"] = json!(1);
        wire["instance"]["coordinator"]["epoch"] = json!(2);
        assert!(
            owner
                .import_work_driver(&serde_json::to_vec(&wire)?)
                .is_err()
        );

        let mut reply = AssistantWorkDriverStatusReply {
            request: first.request(&owner)?,
            job_revision: 0,
            attempt_epoch: 0,
            state: WireState::Ready,
            updated_at: serde_json::from_value(json!("2026-04-04T00:00:00Z"))?,
        };
        let initial = first.observe(reply.clone())?;
        assert_eq!(initial, second.observe(reply.clone())?);
        assert_eq!(initial.attempt_epoch, 0);
        reply.job_revision = 1;
        reply.attempt_epoch = 1;
        reply.state = WireState::Running;
        first.observe(reply.clone())?;
        let mut expired = reply.clone();
        expired.state = WireState::OutcomeUnknown;
        first.observe(expired)?;
        assert!(first.observe(reply.clone()).is_err());
        reply.job_revision = 2;
        reply.state = WireState::Completed;
        let final_status = first.observe(reply.clone())?;
        assert_eq!(final_status, second.observe(reply.clone())?);
        let mut inconsistent = reply.clone();
        inconsistent.job_revision += 1;
        inconsistent.state = WireState::Running;
        assert!(first.observe(inconsistent).is_err());
        first.retire();
        assert!(first.request(&owner).is_err());
        assert!(first.observe(reply.clone()).is_err());
        assert!(second.observe(reply).is_ok());
        let next = owner.import_work_driver(&document)?;
        owner.clear();
        assert!(next.request(&owner).is_err());
        Ok(())
    }

    #[test]
    fn activity_selector_is_bounded_and_proves_neither_selection_nor_grant() -> TestResult {
        let (selection, document) = fixture()?;
        let reference = selection.import_activity(&document)?;
        assert_eq!(reference.trigger_id(), "fixture-trigger");
        assert_eq!(reference.work_id(), "fixture-work");
        let (other, _) = fixture()?;
        assert!(reference.request(&other).is_err());
        assert!(
            PersonalUiaSelection::default()
                .import_activity(&document)
                .is_err()
        );
        assert!(
            selection
                .import_activity(&vec![b' '; MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES + 1])
                .is_err()
        );

        let mut wire: serde_json::Value = serde_json::from_slice(&document)?;
        wire["work_id"] = "wrong / work".into();
        assert!(
            selection
                .import_activity(&serde_json::to_vec(&wire)?)
                .is_err()
        );
        wire["work_id"] = "fixture-work".into();
        wire["instance"]["key"]["scope"]["user_id"] = "foreign-owner".into();
        assert!(
            selection
                .import_activity(&serde_json::to_vec(&wire)?)
                .is_err()
        );
        wire["instance"]["key"]["scope"]["user_id"] = "fixture-owner".into();
        wire["status"] = "completed".into();
        assert!(
            selection
                .import_activity(&serde_json::to_vec(&wire)?)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn old_activity_reference_cannot_follow_a_coordinator_restart_or_revocation() -> TestResult {
        let (mut selection, document) = fixture()?;
        let old = selection.import_activity(&document)?;
        let mut current = selection.presentation().ok_or("selection missing")?.clone();
        current.instance.coordinator.epoch = NonZeroU64::MIN.checked_add(1).ok_or("epoch")?;
        let ticket = selection.begin_refresh().ok_or("refresh ticket")?;
        assert_eq!(
            selection.apply_reauthorization(ticket, current.clone())?,
            PersonalUiaUpdate::Applied
        );
        assert!(old.request(&selection).is_err());
        assert!(selection.import_activity(&document).is_err());

        let new = serde_json::to_vec(&json!({
            "instance": current.instance,
            "config_revision": current.config_revision,
            "trigger_id": old.trigger_id(),
            "work_id": old.work_id(),
        }))?;
        let revoked = selection.import_activity(&new)?;
        revoked.retire();
        assert!(revoked.request(&selection).is_err());
        let cleared = selection.import_activity(&new)?;
        selection.clear();
        assert!(cleared.request(&selection).is_err());
        Ok(())
    }

    #[test]
    fn expired_activity_cannot_return_to_running_at_the_same_revision() -> TestResult {
        let (selection, document) = fixture()?;
        let activity = selection.import_activity(&document)?;
        let mut wire: serde_json::Value = serde_json::from_slice(&document)?;
        wire["job_revision"] = 2.into();
        wire["state"] = "running".into();
        wire["updated_at"] = "2026-04-04T00:00:00Z".into();
        let running: AssistantJobStatusReply = serde_json::from_value(wire)?;
        let mut expired = running.clone();
        expired.state = WireState::OutcomeUnknown;
        activity.observe(running.clone())?;
        let status = activity.observe(expired.clone())?;
        assert_eq!(status.state, AssistantActivityState::OutcomeUnknown);
        assert!(status.result.is_none());
        assert_eq!(activity.observe(expired.clone())?, status);
        assert!(activity.observe(running).is_err());
        expired.state = WireState::Blocked;
        assert!(activity.observe(expired.clone()).is_err());
        expired.job_revision += 1;
        assert_eq!(
            activity.observe(expired)?.state,
            AssistantActivityState::Blocked
        );
        Ok(())
    }

    #[test]
    fn activity_observation_is_idempotent_and_rejects_stale_or_conflicting_replies() -> TestResult {
        let (selection, document) = fixture()?;
        let activity = selection.import_activity(&document)?;
        let mut wire: serde_json::Value = serde_json::from_slice(&document)?;
        wire["job_revision"] = 4.into();
        wire["state"] = "completed".into();
        wire["updated_at"] = "2026-04-04T00:00:00Z".into();
        wire["result"] = json!({
            "attempt_epoch": 1, "sequence": 1, "verified_criteria": 2,
            "requires_owner_acceptance": true,
        });
        let first = activity.observe(serde_json::from_value(wire.clone())?)?;
        assert_eq!(
            first,
            activity.observe(serde_json::from_value(wire.clone())?)?
        );
        assert_eq!(first.state, AssistantActivityState::Completed);
        assert!(
            first
                .result
                .ok_or("fixture outcome")?
                .requires_owner_acceptance
        );
        wire["job_revision"] = 3.into();
        assert!(
            activity
                .observe(serde_json::from_value(wire.clone())?)
                .is_err()
        );
        wire["job_revision"] = 4.into();
        wire["result"]["verified_criteria"] = 3.into();
        assert!(
            activity
                .observe(serde_json::from_value(wire.clone())?)
                .is_err()
        );
        wire["job_revision"] = 5.into();
        wire["work_id"] = "wrong-work".into();
        assert!(
            activity
                .observe(serde_json::from_value(wire.clone())?)
                .is_err()
        );
        wire["work_id"] = "fixture-work".into();
        assert_eq!(
            activity
                .observe(serde_json::from_value(wire)?)?
                .job_revision,
            5
        );
        Ok(())
    }
}
