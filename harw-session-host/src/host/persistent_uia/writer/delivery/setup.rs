//! One read of the owner's approved local handoff. No bootstrap, credential,
//! profile or model operation is exposed to the carrier.

use std::{sync::Arc, task::Poll};

use harw_protocol::{
    ClientCaps, PortError,
    uia::{
        AssistantCapability as Cap, AssistantSetupHandoff, AssistantSetupReply,
        AssistantSetupRequest, AssistantSetupStepId, AssistantSetupSteps,
    },
};
use harw_types::PermissionTier;
use jiff::Timestamp;

use super::{AssistantDeliveryGuard, AssistantDeliveryScope, HostConnection, unavailable};
use crate::{AssistantAdmission, HostError, SessionHost, uia_catalog::PersonalUiaRecord};

/// The host already holds delivery authority for the exact member, grant,
/// epoch and catalog. Only a local, read-only snapshot may be used here.
pub trait AssistantSetupProvider: Send + Sync {
    fn read_setup(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Result<AssistantSetupProjection, HostError>;
}

/// The local setup plan. Asked only after every authority, store and notebook
/// lock is released.
pub trait AssistantSetupStepsSource: Send + Sync {
    fn observe(&self, recheck: Option<AssistantSetupStepId>) -> AssistantSetupSteps;
}

/// Check and hold the original notebook revision and device enrollment for
/// one synchronous socket poll. Never wait for a contended notebook lock.
pub trait AssistantNotebookWitness: Send + Sync {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError>;

    /// Defer a known, retryable authority check only before entering the
    /// socket callback. The caller drops all locks before scheduling a retry.
    fn poll_while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        self.while_current(transmit).map(Poll::Ready)
    }
}

/// The redacted value and a local-only, non-transferable witness.
pub struct AssistantSetupProjection {
    pub handoff: Option<AssistantSetupHandoff>,
    /// Present only where this enrollment may read the plan.
    pub steps: Option<Box<dyn AssistantSetupStepsSource>>,
    pub witness: Box<dyn AssistantNotebookWitness>,
}

struct SetupWitness {
    inner: Box<dyn AssistantNotebookWitness>,
    expires_at: Timestamp,
}

impl AssistantNotebookWitness for SetupWitness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.inner.while_current(&mut || {
            if Timestamp::now() >= self.expires_at {
                return Err(PortError::Revoked);
            }
            transmit()
        })
    }
}

/// Re-enter all ordered authority gates, including the notebook, after any
/// partial transport poll. No locks or decrypted data survive a wait.
pub struct AssistantNotebookDeliveryGuard {
    pub(super) guard: AssistantDeliveryGuard,
    pub(super) witness: Box<dyn AssistantNotebookWitness>,
}

impl AssistantNotebookDeliveryGuard {
    /// # Errors
    /// The selection, grant, owner, enrollment or source became unavailable.
    pub fn try_release(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        match self.guard.try_with_bound_authority(|| {
            Ok(self.witness.poll_while_current(&mut || {
                if Timestamp::now() >= self.guard.admission.expires_at {
                    return Err(PortError::Revoked);
                }
                transmit()
            }))
        })? {
            Poll::Ready(reply) => reply,
            Poll::Pending => Ok(Poll::Pending),
        }
    }
}

impl SessionHost {
    /// Install the independent read-only setup source for this coordinator.
    pub fn install_persistent_uia_setup(
        &self,
        provider: Arc<dyn AssistantSetupProvider>,
    ) -> Result<(), HostError> {
        let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
        if self.is_draining() || authority.writer.get().is_none() {
            return Err(unavailable());
        }
        authority.setup.set(provider).map_err(|_| unavailable())
    }

    #[must_use]
    pub fn persistent_uia_setup_available(&self) -> bool {
        self.persistent_uia_history_available()
            && self
                .inner
                .persistent_uia
                .get()
                .is_some_and(|authority| authority.setup.get().is_some())
    }
}

impl HostConnection {
    /// Read only the active instance's minimal shared setup evidence. Require
    /// the enrollment's complete grant on the exact revision without giving
    /// the read carrier a steer or approve capability.
    pub async fn persistent_uia_setup(
        self: &Arc<Self>,
        request: AssistantSetupRequest,
    ) -> Result<(AssistantSetupReply, AssistantNotebookDeliveryGuard), HostError> {
        request.validate().map_err(|_| unavailable())?;
        if self.granted()? != ClientCaps::OBSERVE
            || self.identity.principal.tier() != PermissionTier::Owner
            || !self.identity.caps.approve
            || !self.identity.caps.steer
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
        if admission.instance != request.instance || !admission.member.matches(&self.identity) {
            return Err(HostError::NotFound);
        }
        let provider = self
            .persistent_uia_authority(Cap::ReadConversation)?
            .setup
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let permit = READERS
            .try_acquire()
            .map_err(|_| HostError::Busy("Assistant setup busy".into()))?;
        let asked = request.clone();
        let ((mut reply, witness, steps), guard) = self
            .read_status_with_authority(
                admission,
                request.config_revision,
                AssistantDeliveryScope::History,
                permit,
                move |bound, record| {
                    if !record.is_active() || record.definition != request.definition {
                        return Err(HostError::NotFound);
                    }
                    let AssistantSetupProjection {
                        mut handoff,
                        steps,
                        witness,
                    } = provider.read_setup(bound, record)?;
                    let mut expires_at = bound.expires_at;
                    if let Some(item) = &mut handoff {
                        // An older peer would refuse the whole reply over an unknown kind.
                        if item.proposal.as_ref().is_some_and(|proposal| {
                            !request.include_proposal
                                || (proposal.needs_steps() && !request.include_steps)
                        }) {
                            item.proposal = None;
                        }
                        // The same for the further checks.
                        if !request.include_steps
                            && let Some(health) = &mut item.health
                        {
                            health.extended = None;
                        }
                        if let Some(proposal) = &item.proposal {
                            expires_at = expires_at.min(proposal.expires_at());
                        }
                    }
                    let reply = AssistantSetupReply {
                        instance: bound.instance.clone(),
                        definition: record.definition.clone(),
                        config_revision: record.config_revision,
                        grant_revision: bound.grant_revision,
                        checked_at: Timestamp::now(),
                        expires_at,
                        handoff,
                    };
                    reply
                        .validate_for(&request)
                        .map_err(|_| HostError::Revoked)?;
                    let steps = steps.filter(|_| request.include_steps);
                    Ok((reply, witness, steps))
                },
            )
            .await?;
        if let Some(source) = steps {
            let recheck = asked.recheck;
            let steps = tokio::task::spawn_blocking(move || source.observe(recheck))
                .await
                .map_err(|_| unavailable())?;
            if let Some(handoff) = &mut reply.handoff {
                handoff.steps = Some(steps);
            }
            reply.checked_at = Timestamp::now();
            reply.validate_for(&asked).map_err(|_| HostError::Revoked)?;
        }
        let witness = Box::new(SetupWitness {
            inner: witness,
            expires_at: reply.expires_at,
        });
        Ok((reply, AssistantNotebookDeliveryGuard { guard, witness }))
    }
}
