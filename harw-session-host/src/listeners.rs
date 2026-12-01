//! Logical listener registration with an exact owner and revocable admission.
//! An old serving task can never retire the registration of its replacement.

use std::sync::{Arc, Mutex};

use harw_protocol::session_wire::GatewayListenerInfo;
use tokio::sync::watch;

use crate::HostError;

struct Registered {
    info: GatewayListenerInfo,
    owner: Option<Arc<watch::Sender<bool>>>,
}

#[derive(Clone, Default)]
pub(crate) struct ListenerRegistry(Arc<Mutex<Vec<Registered>>>);

impl ListenerRegistry {
    /// Compatibility publication. Replacement retires the former owner.
    pub(crate) fn announce(&self, info: GatewayListenerInfo) {
        if let Ok(mut rows) = self.0.lock() {
            if let Some(old) = rows.iter().find(|row| row.info.name == info.name) {
                if let Some(owner) = &old.owner {
                    owner.send_replace(true);
                }
            }
            rows.retain(|row| row.info.name != info.name);
            rows.push(Registered { info, owner: None });
        }
    }

    pub(crate) fn acquire(&self, info: GatewayListenerInfo) -> Result<ListenerLease, HostError> {
        let mut rows = self.0.lock().map_err(|_| poisoned())?;
        if rows.iter().any(|row| {
            row.info.name == info.name
                && (row.info.enabled || row.owner.as_ref().is_some_and(|owner| !*owner.borrow()))
        }) {
            return Err(HostError::Busy(
                "listener already has a serving owner".into(),
            ));
        }
        let (sender, _) = watch::channel(false);
        let owner = Arc::new(sender);
        let admission = ListenerAdmission {
            registry: self.clone(),
            name: info.name.clone(),
            owner: owner.clone(),
        };
        rows.retain(|row| row.info.name != info.name);
        rows.push(Registered {
            info,
            owner: Some(owner),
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
        self.0.owner.send_replace(true);
        if let Ok(mut rows) = self.0.registry.0.lock() {
            if let Some(row) = rows.iter_mut().find(|row| {
                row.info.name == self.0.name
                    && row
                        .owner
                        .as_ref()
                        .is_some_and(|owner| Arc::ptr_eq(owner, &self.0.owner))
            }) {
                row.info.enabled = false;
                row.owner = None;
            }
        }
    }
}

/// Read-only, exact-registration admission shared with authenticated inlets.
/// A listener with an identical name/address still has a different owner token.
#[derive(Clone)]
pub struct ListenerAdmission {
    registry: ListenerRegistry,
    name: String,
    owner: Arc<watch::Sender<bool>>,
}

impl ListenerAdmission {
    #[must_use]
    pub fn enabled(&self) -> bool {
        if *self.owner.borrow() {
            return false;
        }
        self.registry.0.lock().is_ok_and(|rows| {
            rows.iter().any(|row| {
                row.info.name == self.name
                    && row.info.enabled
                    && row
                        .owner
                        .as_ref()
                        .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner))
            })
        })
    }

    /// Becomes true on owner drop or replacement, and never resets.
    #[must_use]
    pub fn retired(&self) -> watch::Receiver<bool> {
        self.owner.subscribe()
    }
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
    fn owner_drop_retires_all_inlets_and_allows_a_new_owner() -> Result<(), HostError> {
        let registry = ListenerRegistry::default();
        let lease = registry.acquire(info())?;
        let first = lease.admission();
        let clone = first.clone();
        let retired = first.retired();
        assert!(first.enabled() && clone.enabled());
        assert!(matches!(registry.acquire(info()), Err(HostError::Busy(_))));
        drop(lease);
        assert!(*retired.borrow());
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
        assert!(!*admission.retired().borrow());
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
}
