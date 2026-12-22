//! Owner-only state control under the ordered membership, grant, carrier,
//! epoch and catalog gates. A change has exactly one durable revision, either
//! the configuration's or the one of the independent work state.

use harw_protocol::uia::{
    AssistantCapability::ManageLifecycle, AssistantLifecycleAction, AssistantLifecycleReply,
    AssistantLifecycleRequest,
};
use jiff::Timestamp;
use std::{sync::Arc, task::Poll};

use super::{AssistantDeliveryGuard, HostConnection, unavailable};
use crate::{
    HostError, SessionHost,
    uia_catalog::{LifecycleChange, PersonalUiaCatalog, PersonalUiaRecord, PersonalUiaWorkIntake},
};

impl SessionHost {
    /// Negotiation requires a mounted presentation and canonical writer.
    #[must_use]
    pub fn persistent_uia_lifecycle_available(&self) -> bool {
        self.persistent_uia_history_available()
    }
}

#[derive(Clone, Copy)]
enum ReviewedChange {
    Instance(LifecycleChange),
    Work { revision: u64, paused: bool },
}

fn reviewed(
    request: &AssistantLifecycleRequest,
    binding: &PersonalUiaRecord,
    revision: std::num::NonZeroU64,
) -> Result<Option<ReviewedChange>, HostError> {
    if request.instance.key != binding.instance
        || request.instance.coordinator.node != binding.coordinator_node
        || request.instance.coordinator.key_fingerprint != binding.coordinator_key
        || !binding
            .lifecycle
            .visible_at(request.instance.coordinator.epoch)
        || request.definition != binding.definition
        || request.config_revision != binding.config_revision
    {
        return Err(HostError::NotFound);
    }
    let Some(change) = &request.change else {
        return Ok(None);
    };
    if change.grant_revision != revision {
        return Err(HostError::Revoked);
    }
    // As in the local CLI, the work state may also change while the whole
    // instance is paused.
    let change = match (binding.is_active(), change.action, change.work_revision) {
        (true, AssistantLifecycleAction::Pause, None) => {
            ReviewedChange::Instance(LifecycleChange::Pause)
        }
        (false, AssistantLifecycleAction::Resume, None) => {
            ReviewedChange::Instance(LifecycleChange::Resume)
        }
        (_, AssistantLifecycleAction::PauseWork, Some(revision)) => ReviewedChange::Work {
            revision,
            paused: true,
        },
        (_, AssistantLifecycleAction::ResumeWork, Some(revision)) => ReviewedChange::Work {
            revision,
            paused: false,
        },
        _ => return Err(HostError::Revoked),
    };
    Ok(Some(change))
}

/// The catalog also reports a foreign or corrupt file as `Revoked`. A client
/// would take that for lost access and retire its selection.
fn work_state(
    catalog: &PersonalUiaCatalog,
    binding: &PersonalUiaRecord,
) -> Result<PersonalUiaWorkIntake, HostError> {
    catalog
        .work_intake(binding)
        .map_err(|_| HostError::Storage("Assistant work state unreadable".into()))
}

impl HostConnection {
    /// One independent lifecycle read or one transition, followed by a
    /// delivery witness for the resulting revision and original exact grant.
    pub async fn persistent_uia_lifecycle(
        self: &Arc<Self>,
        request: AssistantLifecycleRequest,
    ) -> Result<(AssistantLifecycleReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let admission = self
            .admit_personal_capability(request.instance.key.instance_id.clone(), ManageLifecycle)
            .await?;
        if admission.instance != request.instance || !admission.member.matches(&self.identity) {
            return Err(HostError::NotFound);
        }
        let mount = self
            .persistent_uia_authority(ManageLifecycle)?
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant lifecycle busy".into()))?;
        let connection = Arc::clone(self);
        let current = Arc::new(());
        let attached = Arc::downgrade(&current);
        tokio::task::spawn_blocking(move || {
            let _slot = permit;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .ok_or(HostError::NotFound)?;
            let revision = admission.grant_revision;
            if admission.lifecycle_scope != Some(binding.lifecycle_scope()?) {
                return Err(HostError::NotFound);
            }
            let change = reviewed(&request, &binding, revision)?;
            let (next, intake) = if let Some(change) = change {
                let carrier = connection
                    .persistent_uia_delivery
                    .as_ref()
                    .ok_or(HostError::Revoked)?;
                let result = connection.try_with_ordered_catalog(
                    &admission,
                    ManageLifecycle,
                    carrier,
                    |catalog| {
                        // This is a new custody check on the mounted catalog, under
                        // the live epoch. The operator never sends a host pin.
                        if catalog.read_for_coordinator(&admission.instance)?.as_ref()
                            != Some(&binding)
                            || Timestamp::now() >= admission.expires_at
                            || attached.strong_count() == 0
                        {
                            return Err(HostError::Revoked);
                        }
                        match change {
                            ReviewedChange::Instance(change) => {
                                // An unreadable state must fail before the
                                // durable change, never after it.
                                let intake = request
                                    .include_work
                                    .then(|| work_state(catalog, &binding))
                                    .transpose()?;
                                let next = catalog.change_lifecycle(
                                    &binding,
                                    change,
                                    admission.instance.coordinator.epoch,
                                    binding.lifecycle.host,
                                )?;
                                Ok((next, intake))
                            }
                            ReviewedChange::Work { revision, paused } => {
                                let current = work_state(catalog, &binding)?;
                                if current.revision != revision {
                                    return Err(HostError::Revoked);
                                }
                                let stored = catalog.change_work_intake(
                                    &binding,
                                    current,
                                    paused,
                                    admission.instance.coordinator.epoch,
                                    binding.lifecycle.host,
                                )?;
                                // The record and its revision stay unchanged.
                                Ok((binding.clone(), Some(stored)))
                            }
                        }
                    },
                )?;
                let Poll::Ready(value) = result else {
                    return Err(HostError::Busy("Assistant lifecycle changed".into()));
                };
                value
            } else {
                // Older clients refuse the extra reply fields, so the state is
                // read only on request.
                let intake = request
                    .include_work
                    .then(|| work_state(&mount.catalog, &binding))
                    .transpose()?;
                (binding, intake)
            };
            let reply = AssistantLifecycleReply {
                instance: request.instance.clone(),
                definition: next.definition.clone(),
                config_revision: next.config_revision,
                grant_revision: revision,
                paused: !next.is_active(),
                work_revision: intake.map(|state| state.revision),
                work_paused: intake.map(|state| state.paused),
            };
            reply.validate_for(&request).map_err(|_| unavailable())?;
            let guard = AssistantDeliveryGuard {
                connection,
                admission,
                binding: next,
                capability: ManageLifecycle,
                work_driver_origin: None,
            };
            guard.with_bound_authority(|| Ok(()))?;
            Ok((reply, guard))
        })
        .await
        .map_err(|_| unavailable())?
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use serde_json::json;

    use super::*;
    use crate::uia_catalog::PersonalUiaState;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn key() -> serde_json::Value {
        json!({
            "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                      "tenant":"tenant","user_id":"member"},
            "instance_id":"assistant-1"
        })
    }

    fn definition() -> serde_json::Value {
        json!({"id":"fixture","revision":1,"digest":"ab".repeat(32)})
    }

    fn records() -> TestResult<(PersonalUiaRecord, PersonalUiaRecord)> {
        let active: PersonalUiaRecord = serde_json::from_value(json!({
            "instance":key(), "coordinator_node":"host", "coordinator_key":vec![2u8;32],
            "canonical_session":"canonical-chat", "definition":definition(),
            "config_revision":5
        }))?;
        let mut paused = active.clone();
        paused.lifecycle.state = PersonalUiaState::Paused;
        Ok((active, paused))
    }

    fn request(action: &str, work_revision: Option<u64>) -> TestResult<AssistantLifecycleRequest> {
        Ok(serde_json::from_value(json!({
            "instance":{
                "key":key(),
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":definition(), "config_revision":5,
            "change":{"grant_revision":9,"action":action,"work_revision":work_revision},
            "include_work":work_revision.is_some()
        }))?)
    }

    fn grant() -> TestResult<NonZeroU64> {
        Ok(NonZeroU64::new(9).ok_or("grant revision")?)
    }

    #[test]
    fn a_work_change_keeps_its_reviewed_revision_in_both_instance_states() -> TestResult {
        let (active, paused) = records()?;
        for binding in [&active, &paused] {
            assert!(matches!(
                reviewed(&request("pause_work", Some(0))?, binding, grant()?),
                Ok(Some(ReviewedChange::Work {
                    revision: 0,
                    paused: true
                }))
            ));
            assert!(matches!(
                reviewed(&request("resume_work", Some(4))?, binding, grant()?),
                Ok(Some(ReviewedChange::Work {
                    revision: 4,
                    paused: false
                }))
            ));
        }
        Ok(())
    }

    #[test]
    fn whole_instance_changes_stay_separate() -> TestResult {
        let (active, paused) = records()?;
        assert!(matches!(
            reviewed(&request("pause", None)?, &active, grant()?),
            Ok(Some(ReviewedChange::Instance(LifecycleChange::Pause)))
        ));
        assert!(matches!(
            reviewed(&request("resume", None)?, &paused, grant()?),
            Ok(Some(ReviewedChange::Instance(LifecycleChange::Resume)))
        ));
        assert!(matches!(
            reviewed(&request("pause", None)?, &paused, grant()?),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn another_grant_or_a_mismatched_work_revision_is_refused() -> TestResult {
        let (active, _) = records()?;
        assert!(matches!(
            reviewed(&request("pause_work", Some(4))?, &active, NonZeroU64::MIN),
            Err(HostError::Revoked)
        ));
        for (action, work_revision) in [
            ("pause_work", None),
            ("resume_work", None),
            ("pause", Some(4)),
        ] {
            assert!(matches!(
                reviewed(&request(action, work_revision)?, &active, grant()?),
                Err(HostError::Revoked)
            ));
        }
        Ok(())
    }
}
