//! A Personal UIA activity reference has exactly one read protocol. Reauthorizing
//! after a restart keeps the last accepted observation and changes only the epoch.

use harw_protocol::uia::{AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest};
use harw_types::ContentDigest;

use super::{
    Arc, AssistantInstanceRef, AssistantJobState, AssistantJobStatusReply,
    AssistantJobStatusRequest, ConnectCancellation, Instant, MAX_SELECTION_BYTES, MobileError,
    MobilePersonalUiaActivityKind as Kind, MobilePersonalUiaActivityState as State,
    MobilePersonalUiaActivityStatus as Status, MobilePersonalUiaWorkDriverObservation, Mutex,
    NonZeroU64, PersonalUiaReader, activity_status_progresses, parse_activity_reference,
    refresh_personal_instance, unavailable,
};

pub(super) enum ScopedActivity {
    IntentCycle {
        request: AssistantJobStatusRequest,
        // A cycle prepared on this device retains its issuing visit's binding.
        // Operator-imported references still have only the normal job scope.
        binding: Option<ContentDigest>,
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
                binding: None,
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

    pub(super) fn prepared_cycle(
        request: AssistantJobStatusRequest,
        binding: ContentDigest,
    ) -> Self {
        Self::IntentCycle {
            request,
            binding: Some(binding),
            last: Arc::default(),
        }
    }

    pub(super) fn check_binding(
        &self,
        current: impl FnOnce() -> Result<ContentDigest, MobileError>,
    ) -> Result<(), MobileError> {
        if let Self::IntentCycle {
            binding: Some(saved),
            ..
        } = self
            && *saved != current()?
        {
            return Err(unavailable());
        }
        Ok(())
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
            Self::IntentCycle {
                request,
                binding,
                last,
            } => Self::IntentCycle {
                binding: *binding,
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

    pub(super) fn observe_cycle(
        &self,
        reply: AssistantJobStatusReply,
        device: ContentDigest,
    ) -> Result<Status, MobileError> {
        let Self::IntentCycle { request, last, .. } = self else {
            return Err(unavailable());
        };
        let status = project_cycle(request, &reply, device)?;
        remember(last, reply, activity_status_progresses)?;
        Ok(status)
    }

    pub(super) async fn read(
        &self,
        reader: &PersonalUiaReader,
        deadline: Instant,
        cancel: &ConnectCancellation,
    ) -> Result<Status, MobileError> {
        let dialer = &reader.shared.dialer;
        match self {
            Self::IntentCycle { request, .. } => {
                let connection = reader
                    .carrier(dialer.connect_assistant_activity(
                        &reader.route,
                        &reader.profile,
                        &reader.local,
                        deadline,
                        cancel,
                    ))
                    .await?;
                check_epoch(reader, connection.coordinator_epoch())?;
                let reply = connection
                    .job_status(request.clone(), cancel)
                    .await
                    .map_err(MobileError::from)?;
                let device = super::recovery::device_digest(&reader.local);
                self.observe_cycle(reply, device)
            }
            Self::WorkDriver { request, last } => {
                let connection = reader
                    .carrier(dialer.connect_assistant_work_driver(
                        &reader.route,
                        &reader.profile,
                        &reader.local,
                        deadline,
                        cancel,
                    ))
                    .await?;
                check_epoch(reader, connection.coordinator_epoch())?;
                let reply = connection
                    .work_driver_status(request.clone(), cancel)
                    .await
                    .map_err(MobileError::from)?;
                reply.validate_for(request).map_err(|_| unavailable())?;
                let status = project_work_driver(&reply);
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

fn project_cycle(
    request: &AssistantJobStatusRequest,
    reply: &AssistantJobStatusReply,
    device: ContentDigest,
) -> Result<Status, MobileError> {
    reply.validate_for(request).map_err(|_| unavailable())?;
    let mut status = project(Kind::IntentCycle, reply.state, reply.updated_at.to_string());
    if let Some(result) = &reply.result {
        // The authorized checkpoint survives coordinator restarts and later
        // ledger revisions. Never derive an event from Completed alone.
        let mut bytes = b"harw.android.personal-uia.cycle-notice/v1\0".to_vec();
        serde_json::to_writer(
            &mut bytes,
            &(
                device,
                &reply.instance.key,
                &reply.instance.coordinator.node,
                reply.instance.coordinator.key_fingerprint,
                reply.config_revision,
                &reply.trigger_id,
                &reply.work_id,
                result,
            ),
        )
        .map_err(|_| unavailable())?;
        status.completion_notice_id = Some(ContentDigest::of(&bytes).to_string());
        status.verified_criteria = Some(result.verified_criteria.get());
        status.requires_owner_acceptance = result.requires_owner_acceptance;
    }
    Ok(status)
}

fn project_work_driver(reply: &AssistantWorkDriverStatusReply) -> Status {
    // This display code is stable across reauthorization and separate viewers.
    // It is not the raw job ID or the admission proof and is never read back.
    let mut scoped = b"harw.personal-uia.work-driver-display/v1\0".to_vec();
    scoped.extend_from_slice(reply.request.admission.as_bytes());
    let display_code = ContentDigest::of(&scoped)
        .to_string()
        .chars()
        .take(12)
        .collect();
    let mut status = project(Kind::WorkDriver, reply.state, reply.updated_at.to_string());
    status.work_driver = Some(MobilePersonalUiaWorkDriverObservation {
        display_code,
        job_revision: reply.job_revision,
        attempt_epoch: (reply.attempt_epoch != 0).then_some(reply.attempt_epoch),
    });
    status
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
        completion_notice_id: None,
        work_driver: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_verified_cycle_checkpoint_has_a_device_scoped_notice()
    -> Result<(), Box<dyn std::error::Error>> {
        let wire = json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "named" },
                "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
            },
            "config_revision": 1, "trigger_id": "approved-trigger", "work_id": "real-work",
            "job_revision": 3, "state": "completed", "updated_at": "2026-04-04T00:00:00Z",
            "result": { "attempt_epoch": 1, "sequence": 1, "verified_criteria": 2, "requires_owner_acceptance": true }
        });
        let mut reply: AssistantJobStatusReply = serde_json::from_value(wire)?;
        let selector = |reply: &AssistantJobStatusReply| AssistantJobStatusRequest {
            instance: reply.instance.clone(),
            config_revision: reply.config_revision,
            trigger_id: reply.trigger_id.clone(),
            work_id: reply.work_id.clone(),
        };
        let device = ContentDigest::of(b"phone");
        let request = selector(&reply);
        let id = project_cycle(&request, &reply, device)?
            .completion_notice_id
            .ok_or("missing notice")?;
        assert_eq!(id.len(), 64);
        let other_device = project_cycle(&request, &reply, ContentDigest::of(b"second phone"))?
            .completion_notice_id
            .ok_or("missing notice on other device")?;
        assert_ne!(other_device, id);
        reply.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
        reply.job_revision += 1;
        assert!(project_cycle(&request, &reply, device).is_err());
        let next = selector(&reply);
        assert_eq!(
            project_cycle(&next, &reply, device)?.completion_notice_id,
            Some(id.clone())
        );
        reply.instance.key.instance_id = serde_json::from_value(json!("other"))?;
        assert!(project_cycle(&next, &reply, device).is_err());
        let other = selector(&reply);
        let other_instance = project_cycle(&other, &reply, device)?
            .completion_notice_id
            .ok_or("missing notice on other instance")?;
        assert_ne!(other_instance, id);
        reply
            .result
            .as_mut()
            .ok_or("checkpoint")?
            .requires_owner_acceptance = false;
        assert!(project_cycle(&other, &reply, device).is_err());
        reply.result = None;
        assert!(
            project_cycle(&other, &reply, device)?
                .completion_notice_id
                .is_none()
        );
        reply.state = AssistantJobState::OutcomeUnknown;
        assert!(
            project_cycle(&other, &reply, device)?
                .completion_notice_id
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn work_driver_display_correlation_is_redacted_and_stable_across_epochs()
    -> Result<(), Box<dyn std::error::Error>> {
        let wire = json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "named" },
                "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 4 }
            },
            "config_revision": 1, "work_id": "sensitive-fixture-work-id", "version": 1,
            "admission": "42".repeat(32),
        });
        let mut reply = AssistantWorkDriverStatusReply {
            request: serde_json::from_value(wire)?,
            job_revision: 0,
            attempt_epoch: 0,
            state: AssistantJobState::Ready,
            updated_at: serde_json::from_value(json!("2026-04-04T00:00:00Z"))?,
        };
        assert!(project_work_driver(&reply).completion_notice_id.is_none());
        let ready = project_work_driver(&reply)
            .work_driver
            .ok_or("missing WorkDriver details")?;
        assert_eq!(ready.display_code.len(), 12);
        assert!(
            ready
                .display_code
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        );
        assert_ne!(ready.display_code, reply.request.work_id.as_str());
        assert_ne!(
            ready.display_code,
            &reply.request.admission.to_string()[..12]
        );
        assert_eq!(ready.attempt_epoch, None);

        reply.request.instance.coordinator.epoch =
            NonZeroU64::new(5).ok_or("invalid fixture epoch")?;
        reply.job_revision = 2;
        reply.attempt_epoch = 1;
        reply.state = AssistantJobState::Running;
        let running = project_work_driver(&reply)
            .work_driver
            .ok_or("missing WorkDriver details")?;
        assert_eq!(running.display_code, ready.display_code);
        assert_eq!(running.job_revision, 2);
        assert_eq!(running.attempt_epoch, Some(1));

        reply.request.admission = ContentDigest::of(b"separate fixture admission");
        let other = project_work_driver(&reply)
            .work_driver
            .ok_or("missing WorkDriver details")?;
        assert_ne!(other.display_code, running.display_code);
        Ok(())
    }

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
