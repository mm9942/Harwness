//! Explicit live commissioning for direct attempt grants. The lease nonce
//! and admitted child session do not exist at gateway startup. Each slot
//! is installed by the operator only after both exist.
use std::{path::PathBuf, sync::Arc, time::Duration};

use harw_node_listener::internal_probe::{ChildInfoAttemptRegistration, InternalProbeIntake};
use harw_session_driver::HarwCoreRuntime;
use harw_session_host::SessionHost;

use super::super::FileRevision;
use super::{ConfigPin, PreparedRegistration, directory_identity, prepare_grant};

const SLOTS: usize = 16;

struct Slot {
    revision: FileRevision,
    _registration: Option<ChildInfoAttemptRegistration>,
}

struct Directory {
    path: PathBuf,
    id: (u64, u64),
    settings: Arc<ConfigPin>,
    host: SessionHost,
    core: Arc<HarwCoreRuntime>,
    intake: InternalProbeIntake,
    slots: [Option<Slot>; SLOTS],
}

impl Directory {
    fn current(&self) -> bool {
        !self.host.is_draining()
            && self.settings.current()
            && directory_identity(&self.path).is_ok_and(|id| id == self.id)
    }

    fn scan(mut self) -> Option<Self> {
        if !self.current() {
            return None;
        }
        if !crate::embedded_uia::gateway_mounted() {
            self.slots.fill_with(|| None);
            return Some(self);
        }
        for index in 0..SLOTS {
            let path = self.path.join(index.to_string()).join("grant.toml");
            let Ok(pin) = ConfigPin::open(&path) else {
                self.slots[index] = None;
                continue;
            };
            if self.slots[index]
                .as_ref()
                .is_some_and(|active| active.revision == pin.revision)
            {
                continue;
            }
            // Drop old admission before even reading a replacement. A
            // rejected file stays rejected until another operator install.
            self.slots[index] = None;
            let registration = match prepare_grant(
                &path,
                &self.intake,
                self.settings.clone(),
                self.host.clone(),
                self.core.clone(),
                true,
            ) {
                Ok(PreparedRegistration::Direct(active)) if pin.current() && self.current() => {
                    Some(active)
                }
                _ => {
                    tracing::warn!(slot = index, "direct Internal attempt grant refused");
                    None
                }
            };
            self.slots[index] = Some(Slot {
                revision: pin.revision,
                _registration: registration,
            });
        }
        self.current().then_some(self)
    }
}

pub(in crate::session_listener::internal_probe) struct Running(tokio::task::JoinHandle<()>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(in crate::session_listener::internal_probe) fn start(
    path: PathBuf,
    intake: InternalProbeIntake,
    settings: Arc<ConfigPin>,
    host: SessionHost,
    core: Arc<HarwCoreRuntime>,
) -> Result<Running, String> {
    let mut directory = Directory {
        id: directory_identity(&path)?,
        path,
        settings,
        host,
        core,
        intake,
        slots: std::array::from_fn(|_| None),
    };
    Ok(Running(tokio::spawn(async move {
        loop {
            let Ok(Some(updated)) = tokio::task::spawn_blocking(move || directory.scan()).await
            else {
                return;
            };
            directory = updated;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })))
}
