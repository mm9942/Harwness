//! A Personal UIA activity reference has exactly one read protocol. Reauthorizing
//! after a restart keeps the last accepted observation and changes only the epoch.

use harw_protocol::uia::{AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest};

use super::{
    Arc, AssistantInstanceRef, AssistantJobState, AssistantJobStatusReply,
    AssistantJobStatusRequest, ConnectCancellation, Instant, MAX_SELECTION_BYTES, MobileError,
    MobilePersonalUiaActivityKind as Kind, MobilePersonalUiaActivityState as State,
    MobilePersonalUiaActivityStatus as Status, Mutex, NonZeroU64, PersonalUiaReader,
    activity_status_progresses, parse_activity_reference, refresh_personal_instance, unavailable,
};

pub(super) enum ScopedActivity {
    IntentCycle {
        request: AssistantJobStatusRequest,
        last: Arc<Mutex<Option<AssistantJobStatusReply>>>,
    },
    WorkDriver {
        request: AssistantWorkDriverStatusRequest,
        last: Arc<Mutex<Option<AssistantWorkDriverStatusReply>>>,
    },
}

impl ScopedActivity {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, MobileError> {
        if bytes.is_empty() || bytes.len() > MAX_SELECTION_BYTES {
            return Err(unavailable());
        }
        // Both strict wire schemas reject unknown and duplicate fields. No
        // method fallback is attempted after a reference has been imported.
        if let Ok(request) = parse_activity_reference(bytes) {
            return Ok(Self::IntentCycle {
                request,
                last: Arc::default(),
            });
        }
        let request =
            AssistantWorkDriverStatusRequest::decode_document(bytes).map_err(|_| unavailable())?;
        Ok(Self::WorkDriver {
            request,
            last: Arc::default(),
        })
    }

    pub(super) fn instance(&self) -> &AssistantInstanceRef {
        match self {
            Self::IntentCycle { request, .. } => &request.instance,
            Self::WorkDriver { request, .. } => &request.instance,
        }
    }

    pub(super) fn config_revision(&self) -> NonZeroU64 {
        match self {
            Self::IntentCycle { request, .. } => request.config_revision,
            Self::WorkDriver { request, .. } => request.config_revision,
        }
    }

    pub(super) fn with_instance(
        &self,
        instance: AssistantInstanceRef,
    ) -> Result<Self, MobileError> {
        if instance != refresh_personal_instance(self.instance(), instance.coordinator.epoch.get())?
        {
            return Err(unavailable());
        }
        Ok(match self {
            Self::IntentCycle { request, last } => Self::IntentCycle {
                request: AssistantJobStatusRequest {
                    instance,
                    ..request.clone()
                },
                last: Arc::clone(last),
            },
            Self::WorkDriver { request, last } => Self::WorkDriver {
                request: AssistantWorkDriverStatusRequest {
                    instance,
                    ..request.clone()
                },
                last: Arc::clone(last),
            },
        })
    }

    pub(super) async fn read(
        &self,
        reader: &PersonalUiaReader,
        deadline: Instant,
        cancel: &ConnectCancellation,
    ) -> Result<Status, MobileError> {
        let dialer = &reader.shared.dialer;
        match self {
            Self::IntentCycle { request, last } => {
                let connection = dialer
                    .connect_assistant_activity(
                        &reader.route,
                        &reader.profile,
                        &reader.local,
                        deadline,
                        cancel,
                    )
                    .await
                    .map_err(|_| unavailable())?;
                check_epoch(reader, connection.coordinator_epoch())?;
                let reply = connection
                    .job_status(request.clone(), cancel)
                    .await
                    .map_err(MobileError::from)?;
                reply.validate_for(request).map_err(|_| unavailable())?;
                let mut status =
                    project(Kind::IntentCycle, reply.state, reply.updated_at.to_string());
                if let Some(result) = &reply.result {
                    status.verified_criteria = Some(result.verified_criteria.get());
                    status.requires_owner_acceptance = result.requires_owner_acceptance;
                }
                remember(last, reply, activity_status_progresses)?;
                Ok(status)
            }
            Self::WorkDriver { request, last } => {
                let connection = dialer
                    .connect_assistant_work_driver(
                        &reader.route,
                        &reader.profile,
                        &reader.local,
                        deadline,
                        cancel,
                    )
                    .await
                    .map_err(|_| unavailable())?;
                check_epoch(reader, connection.coordinator_epoch())?;
                let reply = connection
                    .work_driver_status(request.clone(), cancel)
                    .await
                    .map_err(MobileError::from)?;
                reply.validate_for(request).map_err(|_| unavailable())?;
                let status = project(Kind::WorkDriver, reply.state, reply.updated_at.to_string());
                remember(last, reply, |previous, next| next.follows(previous))?;
                Ok(status)
            }
        }
    }
}

fn check_epoch(reader: &PersonalUiaReader, epoch: u64) -> Result<(), MobileError> {
    if !reader.current() {
        return Err(MobileError::Disconnected);
    }
    if epoch != reader.expected.coordinator.epoch.get() {
        return Err(unavailable());
    }
    Ok(())
}

fn remember<R>(
    last: &Mutex<Option<R>>,
    next: R,
    progresses: fn(&R, &R) -> bool,
) -> Result<(), MobileError> {
    let mut observation = last.lock().map_err(|_| unavailable())?;
    if observation
        .as_ref()
        .is_some_and(|seen| !progresses(seen, &next))
    {
        return Err(unavailable());
    }
    *observation = Some(next);
    Ok(())
}

fn project(kind: Kind, state: AssistantJobState, updated_at: String) -> Status {
    Status {
        kind,
        state: match state {
            AssistantJobState::Pending => State::Pending,
            AssistantJobState::Ready => State::Ready,
            AssistantJobState::Running => State::Running,
            AssistantJobState::OutcomeUnknown => State::OutcomeUnknown,
            AssistantJobState::Blocked => State::Blocked,
            AssistantJobState::Completed => State::Completed,
            AssistantJobState::Failed => State::Failed,
            AssistantJobState::TimedOut => State::TimedOut,
            AssistantJobState::Cancelled => State::Cancelled,
        },
        updated_at,
        verified_criteria: None,
        requires_owner_acceptance: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn work_driver_reauthorization_keeps_the_same_job_and_highest_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut wire = json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "named" },
                "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 4 }
            },
            "config_revision": 1, "work_id": "real-work", "version": 1,
            "admission": "42".repeat(32),
        });
        let original = ScopedActivity::decode(&serde_json::to_vec(&wire)?)?;
        let ScopedActivity::WorkDriver { request, last } = &original else {
            return Err("WorkDriver reference decoded as a cycle".into());
        };
        let previous = AssistantWorkDriverStatusReply {
            request: request.clone(),
            job_revision: 2,
            attempt_epoch: 1,
            state: AssistantJobState::Completed,
            updated_at: serde_json::from_value(json!("2026-04-04T00:00:00Z"))?,
        };
        remember(last, previous.clone(), |prev, next| next.follows(prev))?;
        let mut next = refresh_personal_instance(original.instance(), 5)?;
        let next_visit = original.with_instance(next.clone())?;
        next.coordinator.key_fingerprint = [3u8; 32];
        assert!(original.with_instance(next).is_err());
        assert!(
            next_visit
                .with_instance(original.instance().clone())
                .is_err()
        );
        let ScopedActivity::WorkDriver { request, last } = next_visit else {
            return Err("lost WorkDriver kind after refresh".into());
        };
        assert_eq!(request.instance.coordinator.epoch.get(), 5);
        assert_eq!(request.admission, previous.request.admission);
        let mut late = previous.clone();
        late.request = request.clone();
        late.job_revision -= 1;
        late.state = AssistantJobState::Running;
        assert!(remember(&last, late, |prev, next| next.follows(prev)).is_err());
        remember(
            &last,
            AssistantWorkDriverStatusReply {
                request,
                ..previous
            },
            |prev, next| next.follows(prev),
        )?;
        wire["trigger_id"] = json!("unrelated-cycle");
        assert!(ScopedActivity::decode(&serde_json::to_vec(&wire)?).is_err());
        wire.as_object_mut().ok_or("fixture")?.remove("trigger_id");
        wire["admission"] = json!("00".repeat(32));
        assert!(ScopedActivity::decode(&serde_json::to_vec(&wire)?).is_err());
        assert!(ScopedActivity::decode(&vec![0; MAX_SELECTION_BYTES + 1]).is_err());
        Ok(())
    }
}
