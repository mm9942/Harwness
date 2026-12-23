//! One dedicated human notebook operation. The host supplies the exact current
//! identity, grant, coordinator and active record. The provider separately
//! enforces per-device notebook sharing and revision CAS under its lock.

use std::{num::NonZeroU64, sync::Arc};

use harw_protocol::{
    ClientCaps,
    uia::{
        AssistantCapability as Cap, AssistantWorkbenchReply, AssistantWorkbenchRequest,
        AssistantWorkbenchResult,
    },
};
use harw_types::PermissionTier;
use jiff::Timestamp;

use super::{
    AssistantDeliveryScope, AssistantNotebookDeliveryGuard, AssistantNotebookWitness,
    HostConnection, unavailable,
};
use crate::{AssistantAdmission, HostError, SessionHost, uia_catalog::PersonalUiaRecord};

pub struct AssistantWorkbenchProjection {
    pub sharing_revision: NonZeroU64,
    pub writable: bool,
    pub result: AssistantWorkbenchResult,
    pub witness: Box<dyn AssistantNotebookWitness>,
}

/// Called inside ordered owner authority. The implementation must recheck
/// the visit's lifetime before publishing a mutation and cannot make any
/// network calls or start jobs in this transaction.
pub trait AssistantWorkbenchProvider: Send + Sync {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantWorkbenchRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<AssistantWorkbenchProjection, HostError>;
}

impl SessionHost {
    pub fn install_persistent_uia_workbench(
        &self,
        provider: Arc<dyn AssistantWorkbenchProvider>,
    ) -> Result<(), HostError> {
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        if self.is_draining() || authority.writer.get().is_none() {
            return Err(unavailable());
        }
        authority.workbench.set(provider).map_err(|_| unavailable())
    }

    #[must_use]
    pub fn persistent_uia_workbench_available(&self) -> bool {
        self.persistent_uia_history_available()
            && self
                .inner
                .persistent_uia
                .get()
                .is_some_and(|a| a.workbench.get().is_some())
    }
}

impl HostConnection {
    pub async fn persistent_uia_workbench(
        self: &Arc<Self>,
        request: AssistantWorkbenchRequest,
    ) -> Result<(AssistantWorkbenchReply, AssistantNotebookDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        let expected = ClientCaps {
            observe: true,
            steer: true,
            ..ClientCaps::NONE
        };
        if self.granted()? != expected
            || self.identity.principal.tier() != PermissionTier::Owner
            || !self.identity.caps.approve
            || !self.identity.caps.steer
            || self.persistent_uia_delivery.is_none()
        {
            return Err(unavailable());
        }
        let admission = self
            .admit_personal_read(
                request.instance.key.instance_id.clone(),
                Cap::ReadConversation,
                true,
            )
            .await?;
        if admission.instance != request.instance
            || !admission.member.matches(&self.identity)
            || admission.grant_revision != request.grant_revision
        {
            return Err(HostError::NotFound);
        }
        let provider = self
            .persistent_uia_authority(Cap::ReadConversation)?
            .workbench
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        static VISITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let permit = VISITS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant notebook busy".into()))?;
        let active = Arc::new(());
        let attached = Arc::downgrade(&active);
        let ((reply, witness), guard) = self
            .read_status_with_authority(
                admission,
                request.config_revision,
                AssistantDeliveryScope::History,
                permit,
                move |bound, record| {
                    if !record.is_active()
                        || record.definition != request.definition
                        || attached.strong_count() == 0
                    {
                        return Err(HostError::Revoked);
                    }
                    let projection = provider.execute(bound, record, &request, &|| {
                        attached.strong_count() != 0 && Timestamp::now() < bound.expires_at
                    })?;
                    let reply = AssistantWorkbenchReply {
                        instance: bound.instance.clone(),
                        definition: record.definition.clone(),
                        config_revision: record.config_revision,
                        grant_revision: bound.grant_revision,
                        checked_at: Timestamp::now(),
                        expires_at: bound.expires_at,
                        sharing_revision: projection.sharing_revision,
                        writable: projection.writable,
                        result: projection.result,
                    };
                    reply
                        .validate_for(&request)
                        .map_err(|_| HostError::Revoked)?;
                    Ok((reply, projection.witness))
                },
            )
            .await?;
        Ok((reply, AssistantNotebookDeliveryGuard { guard, witness }))
    }
}
