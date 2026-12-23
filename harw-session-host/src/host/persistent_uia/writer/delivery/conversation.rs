//! Second conversation version of one personal UIA: submit, history, the live
//! view and attachments. Admission is short and holds every ordered gate. The
//! installed provider then runs without any gate, lock or slot, because a live
//! poll or a file transfer may take long. Each release checks the complete
//! current authority again.

use std::{
    num::{NonZeroU16, NonZeroU64},
    sync::Arc,
    task::Poll,
};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantAttachmentCapabilityReply, AssistantAttachmentCapabilityRequest,
        AssistantAttachmentPutReply, AssistantAttachmentPutRequest, AssistantAttachmentReadReply,
        AssistantAttachmentReadRequest, AssistantCapability as Cap, AssistantEffectiveTurn,
        AssistantHistoryAttachment, AssistantInstanceId, AssistantLiveAction, AssistantLiveReply,
        AssistantLiveRequest, AssistantSubmitV2Outcome, AssistantSubmitV2Request,
        AssistantUsedTool,
    },
};
use harw_types::{ThreadId, cancel::CancelToken};
use tokio::sync::{Semaphore, SemaphorePermit};

use super::super::{AssistantHistoryCursor, AssistantHistoryPage};
use super::{
    AssistantDeliveryGuard, AssistantDeliveryScope, AssistantSubmitHorizon, HostConnection,
    unavailable,
};
use crate::{AssistantAdmission, HostError, SessionHost, uia_catalog::PersonalUiaRecord};

// Bound only the admission. Both classes are separate, so waiting readers can
// never keep a stop from being admitted.
static READS: Semaphore = Semaphore::const_new(4);
static CONTROLS: Semaphore = Semaphore::const_new(8);

/// Select one page of an exact conversation. The listener has already resolved
/// its opaque token to the host cursor issued for this same thread.
pub struct AssistantHistoryV2Query {
    pub instance_id: AssistantInstanceId,
    pub config_revision: NonZeroU64,
    /// Absent selects the canonical conversation.
    pub thread_id: Option<ThreadId>,
    pub before: Option<AssistantHistoryCursor>,
    pub limit: NonZeroU16,
}

/// What the second version adds to one message.
#[derive(Default)]
pub struct AssistantHistoryV2Details {
    /// Absent when unknown, and always on a user message.
    pub turn: Option<AssistantEffectiveTurn>,
    /// The tools a reply used. Absent when unknown, and always on a user message.
    pub tools: Option<Vec<AssistantUsedTool>>,
    /// All files of the message, including those not listed here.
    pub attachment_count: u16,
    pub attachments: Vec<AssistantHistoryAttachment>,
}

/// One details entry per message, in page order.
pub struct AssistantHistoryV2Read {
    pub page: AssistantHistoryPage,
    pub details: Vec<AssistantHistoryV2Details>,
}

/// One admitted call on its own connection. It is no transferable grant: each
/// commit and each delivery checks the original authority again.
#[derive(Clone)]
pub struct AssistantConversationVisit {
    guard: Arc<AssistantDeliveryGuard>,
}

impl AssistantConversationVisit {
    #[must_use]
    pub fn connection(&self) -> &Arc<HostConnection> {
        &self.guard.connection
    }

    #[must_use]
    pub fn admission(&self) -> &AssistantAdmission {
        &self.guard.admission
    }

    #[must_use]
    pub fn record(&self) -> &PersonalUiaRecord {
        &self.guard.binding
    }

    /// Short commits only: runs under the full live authority. `Pending` means
    /// a gate was contended and the action did not run.
    ///
    /// # Errors
    /// The authority of this call is gone, or the action failed.
    pub fn while_current(
        &self,
        action: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        self.guard.try_release(action)
    }
}

/// Starts or queues one turn. The host calls this exactly once per consumed
/// history proof and never again after an error. The provider must acquire the
/// writer with this same horizon, or bind an explicitly queued message to the
/// new head itself.
///
/// All outcomes except `RefreshRequired` must be certain. A requested `cancel`
/// ends the turn as `Stopped` or `Withdrawn` only if no reply was committed.
/// An unknown `thread_id` must be answered with `NotFound` and
/// never served from the canonical conversation.
pub trait AssistantSubmitV2Provider: Send + Sync {
    fn submit(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitV2Request,
        cancel: CancelToken,
    ) -> PortFuture<'_, AssistantSubmitV2Outcome>;
}

/// Reads one page through `HostConnection::read_persistent_uia_history` and
/// adds the details per message. An unknown `thread_id` must be
/// answered with `NotFound` and never served from the canonical conversation.
pub trait AssistantHistoryV2Provider: Send + Sync {
    fn read(
        &self,
        connection: Arc<HostConnection>,
        request: AssistantHistoryV2Query,
    ) -> PortFuture<'_, AssistantHistoryV2Read>;
}

/// Serves the live view. `Next` may wait as long as the request allows, so no
/// lock may span that wait. Stop and withdraw act only on a request of this
/// same device and commit inside `while_current`. An unknown
/// `thread_id` must be answered with `NotFound` and never served from the
/// canonical conversation.
pub trait AssistantTurnLiveProvider: Send + Sync {
    fn live(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantLiveRequest,
    ) -> PortFuture<'_, AssistantLiveReply>;
}

/// Receives one step of an upload. A stored change must commit inside
/// `while_current` of this visit.
pub trait AssistantAttachmentPutProvider: Send + Sync {
    fn put(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentPutRequest,
    ) -> PortFuture<'_, AssistantAttachmentPutReply>;
}

/// Reads part of a file of one recorded message. Without a thread store, a
/// `thread_id` must be answered with `NotFound`.
pub trait AssistantAttachmentReadProvider: Send + Sync {
    fn read(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentReadRequest,
    ) -> PortFuture<'_, AssistantAttachmentReadReply>;
}

/// Reports what the current model of the instance accepts. An unknown support
/// stays unknown.
pub trait AssistantAttachmentCapabilityProvider: Send + Sync {
    fn capability(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentCapabilityRequest,
    ) -> PortFuture<'_, AssistantAttachmentCapabilityReply>;
}

macro_rules! conversation_mount {
    ($field:ident, $provider:ident, $install:ident, $available:ident) => {
        impl SessionHost {
            pub fn $install(&self, provider: Arc<dyn $provider>) -> Result<(), HostError> {
                let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
                if self.is_draining() || authority.writer.get().is_none() {
                    return Err(unavailable());
                }
                authority.$field.set(provider).map_err(|_| unavailable())
            }

            #[must_use]
            pub fn $available(&self) -> bool {
                self.persistent_uia_history_available()
                    && self
                        .inner
                        .persistent_uia
                        .get()
                        .is_some_and(|authority| authority.$field.get().is_some())
            }
        }
    };
}

conversation_mount!(
    submit_v2,
    AssistantSubmitV2Provider,
    install_persistent_uia_submit_v2,
    persistent_uia_submit_v2_available
);
conversation_mount!(
    history_v2,
    AssistantHistoryV2Provider,
    install_persistent_uia_history_v2,
    persistent_uia_history_v2_available
);
conversation_mount!(
    turn_live,
    AssistantTurnLiveProvider,
    install_persistent_uia_turn_live,
    persistent_uia_turn_live_available
);
conversation_mount!(
    attachment_put,
    AssistantAttachmentPutProvider,
    install_persistent_uia_attachment_put,
    persistent_uia_attachment_put_available
);
conversation_mount!(
    attachment_read,
    AssistantAttachmentReadProvider,
    install_persistent_uia_attachment_read,
    persistent_uia_attachment_read_available
);
conversation_mount!(
    attachment_capability,
    AssistantAttachmentCapabilityProvider,
    install_persistent_uia_attachment_capability,
    persistent_uia_attachment_capability_available
);

fn live_scope(action: &AssistantLiveAction) -> AssistantDeliveryScope {
    match action.capability() {
        Cap::ReadConversation => AssistantDeliveryScope::History,
        _ => AssistantDeliveryScope::TurnConfirmation,
    }
}

fn admission_slot(scope: AssistantDeliveryScope) -> Result<SemaphorePermit<'static>, HostError> {
    let slots = match scope {
        AssistantDeliveryScope::TurnConfirmation => &CONTROLS,
        _ => &READS,
    };
    slots
        .try_acquire()
        .map_err(|_| HostError::Busy("Assistant conversation busy".into()))
}

fn invalid() -> PortError {
    PortError::Protocol("invalid Assistant conversation request".into())
}

/// Neither host details nor provider text may reach the carrier.
fn neutral(error: PortError) -> PortError {
    match error {
        PortError::NotFound | PortError::Denied(_) => PortError::NotFound,
        PortError::Revoked => PortError::Revoked,
        PortError::Busy(_) => PortError::Busy("Assistant conversation is busy".into()),
        _ => PortError::Transport("Assistant conversation unavailable".into()),
    }
}

fn refused(error: HostError) -> PortError {
    neutral(error.into())
}

impl HostConnection {
    /// Admit one call on its exact active instance. Sending needs both the
    /// conversation read and the send right of one unchanged grant.
    async fn conversation_visit(
        self: &Arc<Self>,
        instance_id: &AssistantInstanceId,
        config_revision: NonZeroU64,
        scope: AssistantDeliveryScope,
    ) -> Result<AssistantConversationVisit, HostError> {
        if self.persistent_uia_delivery.is_none() {
            return Err(unavailable());
        }
        let permit = admission_slot(scope)?;
        let admission = self
            .admit_persistent_uia(instance_id.clone(), Cap::ReadConversation)
            .await?;
        if scope == AssistantDeliveryScope::TurnConfirmation {
            let send = self
                .admit_persistent_uia(instance_id.clone(), Cap::SendMessage)
                .await?;
            if send.instance != admission.instance
                || send.member != admission.member
                || send.grant_revision != admission.grant_revision
                || send.expires_at != admission.expires_at
            {
                return Err(HostError::Revoked);
            }
        }
        // The slot ends with this read. The provider runs without it.
        let ((), guard) = self
            .read_status_with_authority(admission, config_revision, scope, permit, |_, record| {
                if record.is_active() {
                    Ok(())
                } else {
                    Err(HostError::Revoked)
                }
            })
            .await?;
        Ok(AssistantConversationVisit {
            guard: Arc::new(guard),
        })
    }

    /// Hand one consumed history proof to the mounted submit provider. After
    /// any error the caller has to treat the outcome as uncertain.
    pub async fn persistent_uia_submit_v2(
        self: &Arc<Self>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitV2Request,
        cancel: CancelToken,
    ) -> Result<AssistantSubmitV2Outcome, PortError> {
        request.validate().map_err(|_| invalid())?;
        if horizon.history_only
            || horizon.instance().key.instance_id != request.instance_id
            || horizon.binding.config_revision != request.config_revision
        {
            return Err(PortError::Revoked);
        }
        let provider = self
            .persistent_uia_authority(Cap::SendMessage)
            .map_err(refused)?
            .submit_v2
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let admission = self
            .admit_persistent_uia(request.instance_id.clone(), Cap::SendMessage)
            .await
            .map_err(refused)?;
        if admission.instance() != horizon.instance() {
            return Err(PortError::Revoked);
        }
        provider
            .submit(Arc::clone(self), horizon, request, cancel)
            .await
            .map_err(neutral)
    }

    /// Read one page and recheck it against this connection's current grant.
    pub async fn persistent_uia_history_v2(
        self: &Arc<Self>,
        query: AssistantHistoryV2Query,
    ) -> Result<AssistantHistoryV2Read, PortError> {
        let provider = self
            .persistent_uia_authority(Cap::ReadConversation)
            .map_err(refused)?
            .history_v2
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let instance_id = query.instance_id.clone();
        let config_revision = query.config_revision;
        let read = provider
            .read(Arc::clone(self), query)
            .await
            .map_err(neutral)?;
        if read.page.instance.key.instance_id != instance_id
            || read.page.config_revision != config_revision
            || read.details.len() != read.page.messages.len()
        {
            return Err(PortError::Revoked);
        }
        self.revalidate_persistent_uia_history(&read.page)
            .await
            .map_err(refused)?;
        Ok(read)
    }

    /// One bounded poll or control of the live view. A stop is admitted
    /// independently of all running polls.
    pub async fn persistent_uia_turn_live(
        self: &Arc<Self>,
        request: AssistantLiveRequest,
    ) -> Result<(AssistantLiveReply, AssistantConversationVisit), PortError> {
        request.validate().map_err(|_| invalid())?;
        let provider = self
            .persistent_uia_authority(Cap::ReadConversation)
            .map_err(refused)?
            .turn_live
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let visit = self
            .conversation_visit(
                &request.instance_id,
                request.config_revision,
                live_scope(&request.action),
            )
            .await
            .map_err(refused)?;
        let reply = provider
            .live(visit.clone(), request.clone())
            .await
            .map_err(neutral)?;
        if reply.validate_for(&request).is_err() || &reply.instance != visit.admission().instance()
        {
            return Err(PortError::Revoked);
        }
        Ok((reply, visit))
    }

    /// One step of an upload under the current send right.
    pub async fn persistent_uia_attachment_put(
        self: &Arc<Self>,
        request: AssistantAttachmentPutRequest,
    ) -> Result<(AssistantAttachmentPutReply, AssistantConversationVisit), PortError> {
        request.validate().map_err(|_| invalid())?;
        let provider = self
            .persistent_uia_authority(Cap::SendMessage)
            .map_err(refused)?
            .attachment_put
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let visit = self
            .conversation_visit(
                &request.instance_id,
                request.config_revision,
                AssistantDeliveryScope::TurnConfirmation,
            )
            .await
            .map_err(refused)?;
        let reply = provider
            .put(visit.clone(), request.clone())
            .await
            .map_err(neutral)?;
        reply
            .validate_for(&request)
            .map_err(|_| PortError::Revoked)?;
        Ok((reply, visit))
    }

    /// One part of a recorded file under the current read right.
    pub async fn persistent_uia_attachment_read(
        self: &Arc<Self>,
        request: AssistantAttachmentReadRequest,
    ) -> Result<(AssistantAttachmentReadReply, AssistantConversationVisit), PortError> {
        request.validate().map_err(|_| invalid())?;
        let provider = self
            .persistent_uia_authority(Cap::ReadConversation)
            .map_err(refused)?
            .attachment_read
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let visit = self
            .conversation_visit(
                &request.instance_id,
                request.config_revision,
                AssistantDeliveryScope::History,
            )
            .await
            .map_err(refused)?;
        let reply = provider
            .read(visit.clone(), request.clone())
            .await
            .map_err(neutral)?;
        reply
            .validate_for(&request)
            .map_err(|_| PortError::Revoked)?;
        Ok((reply, visit))
    }

    /// What the current model accepts, for a device that may send.
    pub async fn persistent_uia_attachment_capability(
        self: &Arc<Self>,
        request: AssistantAttachmentCapabilityRequest,
    ) -> Result<
        (
            AssistantAttachmentCapabilityReply,
            AssistantConversationVisit,
        ),
        PortError,
    > {
        request.validate().map_err(|_| invalid())?;
        let provider = self
            .persistent_uia_authority(Cap::SendMessage)
            .map_err(refused)?
            .attachment_capability
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let visit = self
            .conversation_visit(
                &request.instance_id,
                request.config_revision,
                AssistantDeliveryScope::TurnConfirmation,
            )
            .await
            .map_err(refused)?;
        let reply = provider
            .capability(visit.clone(), request.clone())
            .await
            .map_err(neutral)?;
        if reply.validate_for(&request).is_err() || &reply.instance != visit.admission().instance()
        {
            return Err(PortError::Revoked);
        }
        Ok((reply, visit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_poll_is_a_read_and_a_control_needs_the_send_right() {
        let next = AssistantLiveAction::Next {
            after: None,
            wait_ms: 0,
        };
        assert!(live_scope(&next) == AssistantDeliveryScope::History);
        for control in [
            AssistantLiveAction::Queue,
            AssistantLiveAction::Stop {
                request_id: "request-1".into(),
            },
            AssistantLiveAction::Withdraw {
                request_id: "request-1".into(),
            },
        ] {
            assert!(live_scope(&control) == AssistantDeliveryScope::TurnConfirmation);
        }
    }

    #[test]
    fn refusals_carry_no_host_or_provider_text() {
        let private = "private detail";
        for error in [
            refused(HostError::Denied(private.into())),
            refused(HostError::Storage(private.into())),
            refused(HostError::Busy(private.into())),
            neutral(PortError::Transport(private.into())),
            neutral(PortError::Protocol(private.into())),
            neutral(PortError::Busy(private.into())),
        ] {
            assert!(!error.to_string().contains(private));
        }
        assert!(matches!(
            refused(HostError::Denied(private.into())),
            PortError::NotFound
        ));
        assert!(matches!(refused(HostError::Revoked), PortError::Revoked));
    }
}
