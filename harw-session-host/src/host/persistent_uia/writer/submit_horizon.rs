//! Verified history horizons for trusted personal turn composition.

use std::sync::Arc;

use harw_protocol::{Cursor, uia::AssistantCapability};
use harw_session_store::TranscriptReader;

use super::super::{AssistantAdmission, HostConnection, unavailable};
use super::{
    AssistantTurnTarget, AssistantTurnWriter, WriterHorizon, WriterMount,
    history::{HistoryHorizon, MAX_TRANSCRIPT_BYTES, reader_permit, verify_horizon},
};
use crate::{HostError, uia_catalog::PersonalUiaRecord};

/// An in-process proof of the exact history available to this viewer.
/// A wire adapter must issue its own opaque handle scoped to its carrier.
#[derive(Clone)]
pub struct AssistantSubmitHorizon {
    pub(super) admission: AssistantAdmission,
    pub(super) binding: PersonalUiaRecord,
    pub(super) horizon: HistoryHorizon,
    pub(super) restriction: Option<super::TurnRestriction>,
    // A continuation proves only the right to deliver a history fragment.
    pub(super) history_only: bool,
}

impl AssistantSubmitHorizon {
    /// Add a host-local constraint to this send. A fresh route with identical
    /// catalog bytes cannot revive a turn whose original inputs changed.
    /// The callback runs under the ordered writer gates. It must not block,
    /// call back into the host, or take an authority lock.
    #[must_use]
    pub fn restrict(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let previous = self.restriction.take();
        self.restriction = Some(Arc::new(move || {
            previous.as_ref().is_none_or(|current| current()) && check()
        }));
        self
    }

    /// Exact authenticated instance whose private history was checked.
    #[must_use]
    pub fn instance(&self) -> &harw_protocol::uia::AssistantInstanceRef {
        self.admission.instance()
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            generation: 0,
            durable: self.horizon.head,
            live: 0,
        }
    }

    fn admits_send(&self, admission: &AssistantAdmission, target: &AssistantTurnTarget) -> bool {
        !self.history_only
            && self.admission.capability == AssistantCapability::ReadConversation
            && admission.capability == AssistantCapability::SendMessage
            && self.admission.connection == admission.connection
            && self.admission.instance == admission.instance
            && self.admission.member == admission.member
            && self.admission.grant_revision == admission.grant_revision
            && self.admission.expires_at == admission.expires_at
            && self.admission.instance == target.instance
            && self.binding.canonical_session == target.canonical_session
            && self.binding.config_revision == target.config_revision
            && self.binding.definition == target.definition
            && self.binding.model_route.as_ref() == Some(&target.model_route)
            && self.cursor() == target.expected_head
    }

    fn check(&self, mount: &WriterMount) -> Result<Option<TranscriptReader>, HostError> {
        if self.history_only || self.restriction.as_ref().is_some_and(|check| !check()) {
            return Err(HostError::Revoked);
        }
        mount.confirm_directory()?;
        let current = mount
            .catalog
            .read_for_coordinator(&self.admission.instance)?;
        if current.as_ref() != Some(&self.binding) {
            return Err(HostError::Revoked);
        }
        let session = &self.binding.canonical_session;
        let mut snapshot = mount.horizon(session, self.horizon.head, MAX_TRANSCRIPT_BYTES)?;
        verify_horizon(session, &mut snapshot, self.horizon)?;
        Ok(snapshot)
    }
}

impl HostConnection {
    /// Convert a locally held, still-current history proof to the runtime's
    /// internal writer cursor. A client-supplied offset cannot call this path.
    /// The caller must pass the same proof into writer admission.
    pub async fn resolve_persistent_uia_submit_horizon(
        &self,
        horizon: &AssistantSubmitHorizon,
    ) -> Result<Cursor, HostError> {
        self.revalidate_persistent_uia(&horizon.admission).await?;
        let mount = self
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(horizon.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let proof = horizon.clone();
        let permit = reader_permit()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            proof.check(&mount).map(|_| ())
        })
        .await
        .map_err(|_| HostError::Storage("personal UIA horizon lookup stopped".into()))??;
        self.revalidate_persistent_uia(&horizon.admission).await?;
        Ok(horizon.cursor())
    }

    /// Take the normal personal writer with an additional exact history
    /// proof. Hashing stays outside the ordered gate. The acquired writer
    /// rechecks the verified snapshot under the transcript lease.
    pub fn acquire_persistent_uia_writer_with_horizon(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        target: AssistantTurnTarget,
        horizon: &AssistantSubmitHorizon,
    ) -> Result<AssistantTurnWriter, HostError> {
        if !horizon.admits_send(&admission, &target) {
            return Err(HostError::Revoked);
        }
        let mount = self
            .persistent_uia_authority(AssistantCapability::SendMessage)?
            .writer_for(admission.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let _permit = reader_permit()?;
        let snapshot = horizon.check(&mount)?;
        let mut writer = self.acquire_personal_writer(
            admission,
            target,
            WriterHorizon::VerifiedSnapshot(snapshot),
        )?;
        writer.restriction.clone_from(&horizon.restriction);
        writer.check_restriction()?;
        Ok(writer)
    }
}
