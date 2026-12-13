//! Read one exact admitted trigger occurrence under independent live authority.

use std::{num::NonZeroU64, sync::Arc};

use harw_job_core::JobDisposition;
use harw_protocol::uia::{
    AssistantCapability, AssistantCycleResult, AssistantInstanceRef, AssistantJobState,
    AssistantJobStatusReply, AssistantJobStatusRequest,
};
use harw_session_store::trigger::{TriggerJobState, TriggerJobStatus, TriggerKey};
use harw_types::WorkId;

use super::super::{HostConnection, SessionHost, unavailable};
use super::{AssistantDeliveryGuard, AssistantDeliveryScope};
use crate::{HostError, membership::VerifiedUserMembership};

/// Read a known trigger occurrence without admitting, reconciling or
/// executing work. The exact viewer grant is held during this callback.
/// Implementations must not re-enter host admission or modify its policy.
pub trait AssistantJobStatusProvider: Send + Sync {
    fn read_job_status(
        &self,
        instance: &AssistantInstanceRef,
        key: &TriggerKey,
        work_id: &WorkId,
        viewer: &VerifiedUserMembership,
        grant_revision: NonZeroU64,
    ) -> Result<Option<(TriggerJobStatus, Option<AssistantCycleResult>)>, HostError>;
}

impl SessionHost {
    /// Mount the activity reader independently of any turn or trigger writer.
    pub fn install_persistent_uia_job_status(
        &self,
        provider: Arc<dyn AssistantJobStatusProvider>,
    ) -> Result<(), HostError> {
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        if self.is_draining() || authority.writer.get().is_none() {
            return Err(unavailable());
        }
        authority
            .job_status
            .set(provider)
            .map_err(|_| unavailable())
    }

    #[must_use]
    pub fn persistent_uia_job_status_available(&self) -> bool {
        self.inner.persistent_uia.get().is_some_and(|authority| {
            authority.job_status.get().is_some()
                && authority.writer.get().is_some()
                && self.admits_owner_epoch(authority.coordinator.epoch)
        })
    }
}

impl HostConnection {
    /// Resolve scope from the verified connection. Retain the same admission
    /// for each transport poll of the returned private reply.
    pub async fn read_persistent_uia_job_status(
        self: &Arc<Self>,
        request: AssistantJobStatusRequest,
    ) -> Result<(AssistantJobStatusReply, AssistantDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let capability = AssistantCapability::ObserveActivity;
        let admission = self
            .admit_persistent_uia(request.instance.key.instance_id.clone(), capability)
            .await?;
        if admission.instance != request.instance {
            return Err(HostError::NotFound);
        }
        let authority = self.persistent_uia_authority(capability)?;
        let provider = authority
            .job_status
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        let mount = authority
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        let connection = Arc::clone(self);

        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant activity read busy".into()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .filter(|binding| binding.config_revision == request.config_revision)
                .ok_or(HostError::NotFound)?;
            let key = TriggerKey {
                tenant: admission.instance.key.scope.tenant.clone(),
                instance: WorkId::try_from_str(admission.instance.key.instance_id.as_str())
                    .map_err(|_| unavailable())?,
                trigger: request.trigger_id.clone(),
            };
            let witness = connection.delivery_guard(
                admission.clone(),
                binding,
                AssistantDeliveryScope::Activity,
            )?;
            let (status, result) = witness
                .with_bound_authority(|| {
                    provider.read_job_status(
                        &admission.instance,
                        &key,
                        &request.work_id,
                        &admission.member,
                        admission.grant_revision,
                    )
                })?
                .filter(|(status, _)| status.work_id == request.work_id)
                .ok_or(HostError::NotFound)?;
            let state = match (status.state, status.disposition) {
                (TriggerJobState::Pending, JobDisposition::Active) => AssistantJobState::Pending,
                (TriggerJobState::Ready, JobDisposition::Active) => AssistantJobState::Ready,
                (TriggerJobState::Running, JobDisposition::Active) => AssistantJobState::Running,
                (TriggerJobState::OutcomeUnknown, JobDisposition::Active) => {
                    AssistantJobState::OutcomeUnknown
                }
                (TriggerJobState::Blocked, JobDisposition::Blocked) => AssistantJobState::Blocked,
                (TriggerJobState::Completed, JobDisposition::Succeeded) => AssistantJobState::Completed,
                (TriggerJobState::Failed, JobDisposition::Failed) => AssistantJobState::Failed,
                (TriggerJobState::Failed, JobDisposition::TimedOut) => AssistantJobState::TimedOut,
                (TriggerJobState::Cancelled, JobDisposition::Cancelled) => AssistantJobState::Cancelled,
                _ => return Err(unavailable()),
            };
            let reply = AssistantJobStatusReply {
                instance: request.instance.clone(),
                config_revision: request.config_revision,
                trigger_id: request.trigger_id.clone(),
                work_id: request.work_id.clone(),
                job_revision: status.revision,
                state,
                updated_at: status.updated_at,
                result,
            };
            reply.validate_for(&request).map_err(|_| unavailable())?;
            Ok((reply, witness))
        })
        .await
        .map_err(|_| unavailable())?
    }
}
