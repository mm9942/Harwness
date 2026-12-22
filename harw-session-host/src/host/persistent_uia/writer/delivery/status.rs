//! Private status reads share the ordered policy gates with outgoing replies.
//! Keep the exact admission, catalog binding and reader slot while waiting.

use std::{
    num::NonZeroU64,
    sync::{Arc, Weak},
    task::Poll,
    time::Duration,
};

use tokio::{
    sync::SemaphorePermit,
    task::spawn_blocking,
    time::{Instant, sleep_until},
};

use super::{
    AssistantAdmission, AssistantDeliveryGuard, AssistantDeliveryScope, HostConnection, unavailable,
};
use crate::{HostError, uia_catalog::PersonalUiaRecord};

const READ_WAIT: Duration = Duration::from_secs(1);
const INITIAL_DELAY: Duration = Duration::from_millis(2);
const MAX_DELAY: Duration = Duration::from_millis(16);

fn busy() -> HostError {
    HostError::Busy("Assistant activity read busy".into())
}

// This budget limits admission to the synchronous provider. It does not
// interrupt a read that has already started or time out the entire RPC.
fn check_wait(request: &Weak<()>, deadline: Instant) -> Result<(), HostError> {
    if request.strong_count() == 0 || Instant::now() >= deadline {
        return Err(busy());
    }
    Ok(())
}

struct StatusRead<F> {
    guard: AssistantDeliveryGuard,
    read: Option<F>,
    request: Weak<()>,
    _permit: SemaphorePermit<'static>,
}

impl<F> StatusRead<F> {
    fn attempt<T>(mut self, deadline: Instant) -> Result<(Self, Poll<T>), HostError>
    where
        F: FnOnce(&AssistantAdmission, &PersonalUiaRecord) -> Result<T, HostError>,
    {
        check_wait(&self.request, deadline)?;
        let outcome = self.guard.try_with_bound_authority(|| {
            // The caller can leave or the budget can expire inside a gate,
            // even on the first attempt before any contention is reported.
            check_wait(&self.request, deadline)?;
            let read = self.read.take().ok_or(HostError::Revoked)?;
            read(&self.guard.admission, &self.guard.binding)
        })?;
        Ok((self, outcome))
    }
}

impl HostConnection {
    pub(in super::super) async fn read_activity_with_authority<T: Send + 'static>(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        revision: NonZeroU64,
        permit: SemaphorePermit<'static>,
        read: impl FnOnce(&AssistantAdmission) -> Result<T, HostError> + Send + 'static,
    ) -> Result<(T, AssistantDeliveryGuard), HostError> {
        self.read_status_with_authority(
            admission,
            revision,
            AssistantDeliveryScope::Activity,
            permit,
            move |bound, _| read(bound),
        )
        .await
    }

    pub(in super::super) async fn read_status_with_authority<T: Send + 'static>(
        self: &Arc<Self>,
        admission: AssistantAdmission,
        revision: NonZeroU64,
        scope: AssistantDeliveryScope,
        permit: SemaphorePermit<'static>,
        read: impl FnOnce(&AssistantAdmission, &PersonalUiaRecord) -> Result<T, HostError>
        + Send
        + 'static,
    ) -> Result<(T, AssistantDeliveryGuard), HostError> {
        if !matches!(
            scope,
            AssistantDeliveryScope::Activity
                | AssistantDeliveryScope::PersonaRevision
                | AssistantDeliveryScope::History
                // Only after a matching SendMessage admission of the caller.
                | AssistantDeliveryScope::TurnConfirmation
        ) {
            return Err(HostError::Revoked);
        }
        let mount = self
            .persistent_uia_authority(scope.capability())?
            .writer_for(&admission.instance)
            .cloned()
            .ok_or(HostError::NotFound)?;
        let connection = Arc::clone(self);
        let active = Arc::new(());
        let request = Arc::downgrade(&active);
        let deadline = Instant::now() + READ_WAIT;
        let mut delay = INITIAL_DELAY;
        let mut attempt = spawn_blocking(move || {
            check_wait(&request, deadline)?;
            let binding = mount
                .catalog
                .read_for_coordinator(&admission.instance)?
                .filter(|binding| binding.config_revision == revision)
                .ok_or(HostError::NotFound)?;
            let guard = connection.delivery_guard(admission, binding, scope)?;
            StatusRead {
                guard,
                read: Some(read),
                request,
                _permit: permit,
            }
            .attempt(deadline)
        });
        loop {
            let (pending, outcome) = attempt.await.map_err(|_| unavailable())??;
            if let Poll::Ready(value) = outcome {
                return Ok((value, pending.guard));
            }
            // Only a contended host mutex can return Pending. All guards
            // have been released and the provider has not run. Re-enter
            // every authority check from the top after a cancellable wait.
            sleep_until((Instant::now() + delay).min(deadline)).await;
            if Instant::now() >= deadline {
                return Err(busy());
            }
            delay = (delay * 2).min(MAX_DELAY);
            attempt = spawn_blocking(move || pending.attempt(deadline));
        }
    }
}
