//! Logical listener registration with an exact owner and revocable admission.
//! An old serving task can never retire the registration of its replacement.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use harw_protocol::session_wire::GatewayListenerInfo;
use tokio::sync::Notify;

use crate::HostError;

struct ServingOwner {
    retired: AtomicBool,
    changed: Notify,
}

impl ServingOwner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            retired: AtomicBool::new(false),
            changed: Notify::new(),
        })
    }

    fn retire(&self) {
        if !self.retired.swap(true, Ordering::AcqRel) {
            self.changed.notify_waiters();
        }
    }

    async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.retired.load(Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }
}

enum RegistrationOwner {
    Legacy,
    Serving(Arc<ServingOwner>),
    RetiredScoped,
}

impl RegistrationOwner {
    fn live(&self) -> Option<&Arc<ServingOwner>> {
        match self {
            Self::Serving(owner) => Some(owner),
            _ => None,
        }
    }
}

struct Registered {
    info: GatewayListenerInfo,
    owner: RegistrationOwner,
}

#[derive(Clone, Default)]
pub(crate) struct ListenerRegistry(Arc<Mutex<Vec<Registered>>>);

impl ListenerRegistry {
    /// Compatibility publication. Replacement retires the former owner.
    pub(crate) fn announce(&self, info: GatewayListenerInfo) {
        let retired = {
            let Ok(mut rows) = self.0.lock() else {
                return;
            };
            let retired = rows
                .iter()
                .find(|row| row.info.name == info.name)
                .and_then(|row| row.owner.live().cloned());
            rows.retain(|row| row.info.name != info.name);
            rows.push(Registered {
                info,
                owner: RegistrationOwner::Legacy,
            });
            retired
        };
        // Notification may synchronously wake a registry reader; no lock is held.
        if let Some(owner) = retired {
            owner.retire();
        }
    }

    pub(crate) fn acquire(&self, info: GatewayListenerInfo) -> Result<ListenerLease, HostError> {
        let mut rows = self.0.lock().map_err(|_| poisoned())?;
        if rows.iter().any(|row| {
            row.info.name == info.name && (row.info.enabled || row.owner.live().is_some())
        }) {
            return Err(HostError::Busy(
                "listener already has a serving owner".into(),
            ));
        }
        let owner = ServingOwner::new();
        let admission = ListenerAdmission {
            registry: self.clone(),
            name: info.name.clone(),
            owner: owner.clone(),
        };
        rows.retain(|row| row.info.name != info.name);
        rows.push(Registered {
            info,
            owner: RegistrationOwner::Serving(owner),
        });
        Ok(ListenerLease(admission))
    }

    pub(crate) fn enabled(&self, name: &str) -> Option<bool> {
        self.0
            .lock()
            .ok()?
            .iter()
            .find(|row| row.info.name == name)
            .map(|row| row.info.enabled)
    }

    pub(crate) fn snapshot(&self) -> Result<Vec<GatewayListenerInfo>, HostError> {
        Ok(self
            .0
            .lock()
            .map_err(|_| poisoned())?
            .iter()
            .map(|row| row.info.clone())
            .collect())
    }

    pub(crate) fn len(&self) -> usize {
        self.0.lock().map(|rows| rows.len()).unwrap_or(0)
    }

    pub(crate) fn set_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<GatewayListenerInfo, HostError> {
        let mut rows = self.0.lock().map_err(|_| poisoned())?;
        let row = rows
            .iter_mut()
            .find(|row| row.info.name == name)
            .ok_or(HostError::NotFound)?;
        if enabled && matches!(row.owner, RegistrationOwner::RetiredScoped) {
            return Err(HostError::Busy("listener needs a new serving owner".into()));
        }
        row.info.enabled = enabled;
        Ok(row.info.clone())
    }
}

fn poisoned() -> HostError {
    HostError::Storage("listener table poisoned".into())
}

/// Serving custody of one registration. Dropping it invalidates every derived
/// admission and signals subscribed transports when the serving owner drops.
/// It is intentionally not Clone. Clone the read-only admission instead.
pub struct ListenerLease(ListenerAdmission);

impl ListenerLease {
    #[must_use]
    pub fn admission(&self) -> ListenerAdmission {
        self.0.clone()
    }
}

impl Drop for ListenerLease {
    fn drop(&mut self) {
        {
            if let Ok(mut rows) = self.0.registry.0.lock() {
                if let Some(row) = rows.iter_mut().find(|row| {
                    row.info.name == self.0.name
                        && row
                            .owner
                            .live()
                            .is_some_and(|owner| Arc::ptr_eq(owner, &self.0.owner))
                }) {
                    row.info.enabled = false;
                    row.owner = RegistrationOwner::RetiredScoped;
                }
            }
        }
        self.0.owner.retire();
    }
}

/// Read-only, exact-registration admission shared with authenticated inlets.
/// A listener with an identical name/address still has a different owner token.
#[derive(Clone)]
pub struct ListenerAdmission {
    registry: ListenerRegistry,
    name: String,
    owner: Arc<ServingOwner>,
}

impl ListenerAdmission {
    fn admits(&self, row: &Registered) -> bool {
        row.info.name == self.name
            && row.info.enabled
            && row
                .owner
                .live()
                .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner))
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.registry
            .0
            .lock()
            .is_ok_and(|rows| rows.iter().any(|row| self.admits(row)))
    }

    /// Order an immediate local effect against disable, drop and replacement
    /// of this exact registration. The action must not reenter the registry.
    pub fn with_live_registration<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        let rows = self.registry.0.lock().ok()?;
        if !rows.iter().any(|row| self.admits(row)) {
            return None;
        }
        let result = effect();
        drop(rows);
        Some(result)
    }

    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.owner.retired.load(Ordering::Acquire)
    }

    /// Wait for owner drop/replacement without exposing a mutable cancellation
    /// token or a read guard that could block retirement. Never resets.
    pub async fn retired(&self) {
        self.owner.wait().await;
    }
}

/// Device IDs with this prefix name the local origin of the server owner.
/// No enrolled device may use it.
pub const LOCAL_OWNER_DEVICE_PREFIX: &str = "local-owner-";

/// The one OS user the owner allowed, as currently verified by the policy.
/// It carries identifiers and therefore has no Debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalOwnerProof {
    pub uid: u32,
    pub instance: harw_protocol::uia::AssistantInstanceKey,
    /// Synthetic member of this local origin, never an enrolled device.
    pub member: crate::membership::VerifiedUserMembership,
}

/// Trusted reader of the local access policy of one profile.
pub trait LocalOwnerAuthority: Send + Sync {
    /// Re-reads the policy and every fact it is bound to. `Ok(None)` means
    /// that local access is off. Anything unreadable is an error.
    fn current(&self) -> Result<Option<LocalOwnerProof>, HostError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::session_wire::ListenerKind;

    fn info() -> GatewayListenerInfo {
        GatewayListenerInfo {
            name: "node".into(),
            kind: ListenerKind::Node,
            address: "accepted-stream".into(),
            enabled: true,
        }
    }

    #[test]
    fn listener_drop_and_replacement_order_against_paused_decision() -> Result<(), HostError> {
        use std::sync::TryLockError;
        use std::sync::mpsc;
        use std::time::Duration;

        let registry = ListenerRegistry::default();
        let first = registry.acquire(info())?;
        let old = first.admission();
        let timeout = Duration::from_secs(2);
        std::thread::scope(|threads| {
            let (paused, pause_seen) = mpsc::channel();
            let (resume, decision_released) = mpsc::channel();
            let before = old.clone();
            let decision = threads.spawn(move || {
                before.with_live_registration(|| {
                    paused.send(()).expect("test can observe decision pause");
                    decision_released
                        .recv_timeout(timeout)
                        .expect("test can release decision");
                })
            });
            pause_seen
                .recv_timeout(timeout)
                .expect("decision reached action");

            let (retiring, retirement_started) = mpsc::channel();
            let (finished, retirement_finished) = mpsc::channel();
            let next_registry = registry.clone();
            let retirement = threads.spawn(move || {
                retiring
                    .send(())
                    .expect("test can observe retirement start");
                drop(first);
                let next = next_registry
                    .acquire(info())
                    .expect("replacement registration");
                finished
                    .send(())
                    .expect("test can observe retirement finish");
                next
            });
            retirement_started
                .recv_timeout(timeout)
                .expect("retirement started");
            assert!(matches!(
                registry.0.try_lock(),
                Err(TryLockError::WouldBlock)
            ));
            assert!(matches!(
                retirement_finished.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            resume.send(()).expect("decision still paused");
            assert_eq!(decision.join().expect("decision thread"), Some(()));
            let next = retirement.join().expect("retirement thread");
            assert!(old.is_retired());
            assert_eq!(old.with_live_registration(|| ()), None);
            assert_eq!(next.admission().with_live_registration(|| ()), Some(()));
        });
        Ok(())
    }

    #[test]
    fn owner_drop_retires_all_inlets_and_allows_a_new_owner() -> Result<(), HostError> {
        let registry = ListenerRegistry::default();
        let lease = registry.acquire(info())?;
        let first = lease.admission();
        let clone = first.clone();
        let retired = first.clone();
        assert!(first.enabled() && clone.enabled());
        assert!(matches!(registry.acquire(info()), Err(HostError::Busy(_))));
        drop(lease);
        assert!(retired.is_retired());
        assert!(!first.enabled() && !clone.enabled());
        assert_eq!(registry.enabled("node"), Some(false));
        let replacement = registry.acquire(info())?;
        assert!(replacement.admission().enabled());
        assert!(!first.enabled());
        Ok(())
    }

    #[test]
    fn old_drop_never_disables_a_replacement_with_identical_display_info() -> Result<(), HostError>
    {
        let registry = ListenerRegistry::default();
        let old = registry.acquire(info())?;
        let admission = old.admission();
        let mut replacement_info = info();
        replacement_info.enabled = false;
        registry.announce(replacement_info);
        let replacement = registry.acquire(info())?;
        drop(old);
        assert!(replacement.admission().enabled());
        assert!(!admission.enabled());
        Ok(())
    }

    #[test]
    fn administrative_pause_preserves_serving_custody() -> Result<(), HostError> {
        let registry = ListenerRegistry::default();
        let lease = registry.acquire(info())?;
        let admission = lease.admission();
        registry.set_enabled("node", false)?;
        assert!(!admission.enabled());
        assert!(!admission.is_retired());
        assert!(matches!(registry.acquire(info()), Err(HostError::Busy(_))));
        registry.set_enabled("node", true)?;
        assert!(admission.enabled());
        assert_eq!(registry.snapshot()?.len(), registry.len());
        Ok(())
    }

    #[test]
    fn scoped_listener_cannot_steal_an_enabled_legacy_registration() {
        let registry = ListenerRegistry::default();
        registry.announce(info());
        assert!(matches!(registry.acquire(info()), Err(HostError::Busy(_))));
        assert_eq!(registry.enabled("node"), Some(true));
    }

    #[test]
    fn retired_scoped_registration_cannot_be_revived_by_an_admin_toggle() -> Result<(), HostError> {
        let registry = ListenerRegistry::default();
        drop(registry.acquire(info())?);
        assert!(registry.set_enabled("node", true).is_err());
        assert_eq!(registry.enabled("node"), Some(false));
        let replacement = registry.acquire(info())?;
        assert!(replacement.admission().enabled());
        Ok(())
    }

    #[test]
    fn retirement_notification_can_synchronously_query_the_registry() -> Result<(), HostError> {
        use std::future::Future;
        use std::task::{Context, Wake, Waker};
        struct ReadOnWake {
            admission: ListenerAdmission,
            observed: AtomicBool,
        }
        impl Wake for ReadOnWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                assert!(!self.admission.enabled());
                self.observed.store(true, Ordering::Release);
            }
        }
        for replacement in [false, true] {
            let registry = ListenerRegistry::default();
            let lease = registry.acquire(info())?;
            let admission = lease.admission();
            let observed = Arc::new(ReadOnWake {
                admission: admission.clone(),
                observed: AtomicBool::new(false),
            });
            let waker = Waker::from(observed.clone());
            let mut context = Context::from_waker(&waker);
            let future = admission.retired();
            tokio::pin!(future);
            assert!(future.as_mut().poll(&mut context).is_pending());
            if replacement {
                let mut info = info();
                info.enabled = false;
                registry.announce(info);
            } else {
                drop(lease);
            }
            assert!(observed.observed.load(Ordering::Acquire));
            assert!(future.as_mut().poll(&mut context).is_ready());
        }
        Ok(())
    }
}
