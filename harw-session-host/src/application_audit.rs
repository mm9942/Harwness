//! Volatile, tenant-bound service observations for the admitted Unix DoD owner.
//! No request fields, device identifiers, terminal input or process output.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use harw_protocol::dod::{
    ApplicationEvent, ApplicationObservation, ApplicationWindow, MAX_APPLICATION_EVENTS,
};
use harw_types::TenantId;

#[derive(Default)]
struct State {
    sequence: u64,
    rows: VecDeque<ApplicationObservation>,
}

struct Sink {
    tenant: Option<TenantId>,
    dropped: AtomicU64,
    state: Mutex<State>,
}

impl Sink {
    fn lost(&self) {
        let _ = self
            .dropped
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(1))
            });
    }
}

/// Write-only sink for trusted in-process service adapters. The default sink
/// discards everything, as does a host without a protected local DoD mount.
#[derive(Clone, Default)]
pub struct ApplicationAudit(Option<Arc<Sink>>);

impl ApplicationAudit {
    pub(crate) fn new(tenant: Option<TenantId>) -> Self {
        Self(Some(Arc::new(Sink {
            tenant,
            dropped: AtomicU64::new(0),
            state: Mutex::new(State::default()),
        })))
    }

    pub(crate) fn matches(&self, tenant: Option<&TenantId>) -> bool {
        self.0
            .as_ref()
            .is_some_and(|sink| sink.tenant.as_ref() == tenant)
    }

    /// The audit path cannot block admission, acquire any service authority
    /// or affect the caller's result.
    pub fn record(&self, event: ApplicationEvent) {
        if self.0.is_some() {
            self.record_at(event, jiff::Timestamp::now().as_second());
        }
    }

    fn record_at(&self, event: ApplicationEvent, observed_unix: i64) {
        let Some(sink) = &self.0 else { return };
        let Ok(mut state) = sink.state.try_lock() else {
            sink.lost();
            return;
        };
        let Some(sequence) = state.sequence.checked_add(1).filter(|_| observed_unix > 0) else {
            sink.lost();
            return;
        };
        if state.rows.len() == MAX_APPLICATION_EVENTS {
            state.rows.pop_front();
            sink.lost();
        }
        state.sequence = sequence;
        state.rows.push_back(ApplicationObservation {
            sequence,
            observed_unix,
            event,
        });
    }

    pub(crate) fn snapshot(&self, host_epoch: u64, as_of_unix: i64) -> Option<ApplicationWindow> {
        let sink = self.0.as_ref()?;
        let state = sink.state.try_lock().ok()?;
        if host_epoch == 0 || as_of_unix <= 0 {
            return None;
        }
        // Do not skip ahead over observations newer than the provider read,
        // even if the realtime clock subsequently moved backwards.
        let rows = state
            .rows
            .iter()
            .take_while(|row| row.observed_unix <= as_of_unix)
            .copied()
            .collect();
        Some(ApplicationWindow {
            host_epoch,
            dropped: sink.dropped.load(Ordering::Relaxed),
            rows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_wrong_tenant_contention_and_overflow_are_explicit() -> Result<(), &'static str> {
        let disabled = ApplicationAudit::default();
        disabled.record(ApplicationEvent::CommandAdmitted);
        assert!(disabled.snapshot(1, 7).is_none());
        let tenant = TenantId::try_from_str("tenant-a").map_err(|_| "tenant")?;
        let other = TenantId::try_from_str("tenant-b").map_err(|_| "tenant")?;
        let audit = ApplicationAudit::new(Some(tenant.clone()));
        assert!(audit.matches(Some(&tenant)));
        assert!(!audit.matches(Some(&other)) && !audit.matches(None));
        let state = audit
            .0
            .as_ref()
            .ok_or("sink")?
            .state
            .lock()
            .map_err(|_| "state")?;
        audit.record_at(ApplicationEvent::DeviceAdmitted, 4);
        drop(state);
        for _ in 0..=MAX_APPLICATION_EVENTS {
            audit.record_at(ApplicationEvent::DeviceRefused, 5);
        }
        audit.record_at(ApplicationEvent::TerminalOpened, 8);
        let window = audit.snapshot(2, 7).ok_or("window")?;
        assert_eq!(window.rows.len(), MAX_APPLICATION_EVENTS - 1);
        assert_eq!(window.dropped, 3);
        assert_eq!(window.rows.first().map(|row| row.sequence), Some(3));
        assert!(
            window
                .rows
                .iter()
                .all(|row| row.event == ApplicationEvent::DeviceRefused)
        );
        assert_eq!(
            audit.snapshot(2, 8).ok_or("later")?.rows.len(),
            MAX_APPLICATION_EVENTS
        );
        Ok(())
    }
}
