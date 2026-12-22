//! A coordinator restart preserves the job. A change back to the original
//! model still leaves old activity replies bound to an obsolete revision.

mod pending;

use std::num::NonZeroU32;

use harw_job_core::JobDisposition;
use harw_protocol::uia::{
    AssistantCapability::ObserveActivity, AssistantCycleResult, AssistantJobState,
    AssistantJobStatusReply, AssistantJobStatusRequest, AssistantWorkDriverStatusReply,
    AssistantWorkDriverStatusRequest,
};
use harw_session_store::trigger::{TriggerJobState, TriggerJobStatus, TriggerKey};
use harw_types::WorkId;
use jiff::Timestamp;

use super::*;
use crate::{
    AssistantDeliveryGuard, AssistantJobStatusProvider, AssistantWorkDriverOrigin,
    AssistantWorkDriverStatusProvider, uia_catalog::PersonalUiaProfilePolicy,
};

// Immutable provider snapshots isolate the host's epoch and catalog checks
// from execution. Neither job advances or acquires a new attempt in this test.
#[derive(Clone)]
struct Jobs {
    origin: VerifiedUserMembership,
    viewer: VerifiedUserMembership,
    driver: AssistantWorkDriverStatusRequest,
    cycle: AssistantJobStatusRequest,
    updated_at: Timestamp,
    reads: Arc<AtomicUsize>,
}

impl AssistantWorkDriverStatusProvider for Jobs {
    fn read_work_driver_status(
        &self,
        request: &AssistantWorkDriverStatusRequest,
        record: &PersonalUiaRecord,
        viewer: &VerifiedUserMembership,
    ) -> Result<(AssistantWorkDriverStatusReply, AssistantWorkDriverOrigin), HostError> {
        assert!(request.instance.key == record.instance);
        assert_eq!(request.config_revision, record.config_revision);
        self.reads.fetch_add(1, Ordering::SeqCst);
        if viewer != &self.viewer || request.work_id != self.driver.work_id {
            return Err(HostError::NotFound);
        }
        // Return the original selector, even if a caller substitutes a new
        // revision or commitment. The host must compare the complete reply.
        let origin = AssistantWorkDriverOrigin::new(
            self.origin.clone(),
            Arc::new(Roster(vec![self.origin.clone()])),
        );
        let reply = AssistantWorkDriverStatusReply {
            request: self.driver.clone(),
            job_revision: 4,
            attempt_epoch: 1,
            state: AssistantJobState::Running,
            updated_at: self.updated_at,
        };
        Ok((reply, origin))
    }
}

impl AssistantJobStatusProvider for Jobs {
    fn read_job_status(
        &self,
        instance: &AssistantInstanceRef,
        key: &TriggerKey,
        work: &WorkId,
        viewer: &VerifiedUserMembership,
        _grant_revision: NonZeroU64,
    ) -> Result<Option<(TriggerJobStatus, Option<AssistantCycleResult>)>, HostError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if viewer != &self.viewer
            || instance != &self.cycle.instance
            || key.tenant != viewer.tenant
            || key.instance.as_str() != instance.key.instance_id.as_str()
            || key.trigger != self.cycle.trigger_id
            || work != &self.cycle.work_id
        {
            return Ok(None);
        }
        let status = TriggerJobStatus {
            work_id: work.clone(),
            revision: 7,
            state: TriggerJobState::Completed,
            disposition: JobDisposition::Succeeded,
            updated_at: self.updated_at,
        };
        let result = AssistantCycleResult {
            attempt_epoch: NonZeroU64::MIN,
            sequence: NonZeroU64::MIN,
            verified_criteria: NonZeroU32::MIN,
            requires_owner_acceptance: true,
        };
        Ok(Some((status, Some(result))))
    }
}

impl Jobs {
    fn new(
        instance: AssistantInstanceRef,
        config_revision: NonZeroU64,
        origin: VerifiedUserMembership,
        viewer: VerifiedUserMembership,
    ) -> TestResult<Self> {
        Ok(Self {
            origin,
            viewer,
            driver: AssistantWorkDriverStatusRequest {
                version: AssistantWorkDriverStatusRequest::VERSION,
                instance: instance.clone(),
                config_revision,
                work_id: WorkId::try_from_str("work-driver-appointment")?,
                admission: ContentDigest::of(b"approved launch"),
            },
            cycle: AssistantJobStatusRequest {
                instance,
                config_revision,
                trigger_id: WorkId::try_from_str("appointment")?,
                work_id: WorkId::try_from_str("trigger-appointment")?,
            },
            updated_at: Timestamp::now(),
            reads: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn install(&self, host: &SessionHost) -> TestResult {
        let jobs = Arc::new(self.clone());
        host.install_persistent_uia_work_driver_status(jobs.clone())?;
        host.install_persistent_uia_job_status(jobs)?;
        Ok(())
    }

    async fn observe(
        &self,
        client: &Arc<HostConnection>,
    ) -> TestResult<(
        AssistantWorkDriverStatusReply,
        AssistantJobStatusReply,
        [AssistantDeliveryGuard; 2],
    )> {
        let (driver, first) = client
            .read_persistent_uia_work_driver_status(self.driver.clone())
            .await?;
        let (cycle, second) = client
            .read_persistent_uia_job_status(self.cycle.clone())
            .await?;
        first.release(&mut || Ok(()))?;
        second.release(&mut || Ok(()))?;
        Ok((driver, cycle, [first, second]))
    }

    async fn assert_stale(&self, client: &Arc<HostConnection>, guards: &[AssistantDeliveryGuard]) {
        assert!(matches!(
            client
                .read_persistent_uia_work_driver_status(self.driver.clone())
                .await,
            Err(HostError::NotFound)
        ));
        assert!(matches!(
            client
                .read_persistent_uia_job_status(self.cycle.clone())
                .await,
            Err(HostError::NotFound)
        ));
        let mut writes = 0;
        for guard in guards {
            assert!(matches!(
                guard.release(&mut || {
                    writes += 1;
                    Ok(())
                }),
                Err(PortError::Revoked)
            ));
        }
        assert_eq!(writes, 0);
    }
}

#[tokio::test]
async fn restart_preserves_work_and_checkpoint_but_profile_return_fences_old_replies() -> TestResult
{
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let mut record = create_record(root.path())?;
    record.profile_policy = Some(PersonalUiaProfilePolicy {
        device_choices: None,
        owner_device: DeviceId::try_from_str("uia-client")?,
        membership_revision: 3,
        destinations: [(
            "approved-provider".into(),
            ContentDigest::of(b"destination"),
        )]
        .into(),
    });
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let readers = [member("tablet", "owner", "tenant", 41)?];
    let (author, first, grants) =
        mount(&fx.host, root.path(), &record, gate.clone(), &readers).await?;
    let origin = author
        .admit_persistent_uia(first.key.instance_id.clone(), SendMessage)
        .await?;
    grants.grant(&readers[0], None, Timestamp::MAX, &[ObserveActivity])?;
    let jobs = Jobs::new(
        first.clone(),
        record.config_revision,
        origin.member().clone(),
        readers[0].clone(),
    )?;
    jobs.install(&fx.host)?;
    let reader = visit(&fx.host, &readers[0], 835, gate.clone()).await?;
    let (running, completed, pending) = jobs.observe(&reader).await?;
    assert_eq!(running.state, AssistantJobState::Running);
    assert_eq!(completed.state, AssistantJobState::Completed);
    assert!(
        completed
            .result
            .is_some_and(|result| result.requires_owner_acceptance)
    );

    let next = SessionHost::open(
        HostConfig::new(fx._dir.path().to_owned()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    let (_, current, _) = mount(&next, root.path(), &record, gate.clone(), &readers).await?;
    assert!(current.coordinator.epoch > first.coordinator.epoch);
    let mut fresh = jobs.clone();
    fresh.driver.instance = current.clone();
    fresh.cycle.instance = current;
    fresh.install(&next)?;
    let reader = visit(&next, &readers[0], 835, gate).await?;
    jobs.assert_stale(&reader, &pending).await;
    let (driver, cycle, pending) = fresh.observe(&reader).await?;
    assert!(driver.follows(&running) && cycle.follows(&completed));
    assert_eq!(driver.job_revision, running.job_revision);
    assert_eq!(driver.attempt_epoch, running.attempt_epoch);
    assert_eq!(cycle.job_revision, completed.job_revision);
    assert_eq!(cycle.result, completed.result);
    let mut other_launch = fresh.driver.clone();
    other_launch.admission = ContentDigest::of(b"another launch");
    assert!(matches!(
        reader
            .read_persistent_uia_work_driver_status(other_launch)
            .await,
        Err(HostError::NotFound)
    ));

    // Keep the new connection and its exact grant. Do not poll the pending
    // writes at B: returning to A alone must not make either usable again.
    let catalog = PersonalUiaCatalog::open(&root.path().join("catalog"))?;
    let mut away = record.clone();
    away.config_revision = record.config_revision.checked_add(1).ok_or("B revision")?;
    away.model_route.as_mut().ok_or("route")?.model = ModelId::try_from_str("model-b")?;
    catalog.try_replace_profile_route(&record, &away)?;
    let mut back = record.clone();
    back.config_revision = away.config_revision.checked_add(1).ok_or("A revision")?;
    catalog.try_replace_profile_route(&away, &back)?;
    fresh.assert_stale(&reader, &pending).await;

    let mut relabeled = fresh.driver;
    relabeled.config_revision = back.config_revision;
    assert!(matches!(
        reader
            .read_persistent_uia_work_driver_status(relabeled)
            .await,
        Err(HostError::NotFound)
    ));
    // An independently authorized read of the same trigger and work can
    // identify the same checkpoint, but starts a separate observation series.
    let mut selected = fresh.cycle;
    selected.config_revision = back.config_revision;
    let (again, guard) = reader.read_persistent_uia_job_status(selected).await?;
    assert_eq!(again.job_revision, cycle.job_revision);
    assert_eq!(again.result, cycle.result);
    assert!(!again.follows(&cycle));
    guard.release(&mut || Ok(()))?;
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}
