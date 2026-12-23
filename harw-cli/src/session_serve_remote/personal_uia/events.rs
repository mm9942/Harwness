//! Wake only the in-memory roster of this ingress. The consumers own separate
//! durable cursors and recheck policy before each individual effect. For
//! finished and blocked work the stored inbox entry itself is that receipt.
//! A watch keeps its position in the notebook, and the entry of an event is
//! the receipt there too. The security consumer reserves an occurrence before
//! its optional message and is independent of the mandatory alerts. The look
//! back makes one attempt a day and reserves it before its single request.
//! The wakes consumer decides about one watch event at a time. It reserves the
//! occurrence before its single request and only does so where it is on.
//! Timers are hints: a delayed tick must never create a second occurrence.
//! The measurements consumer has no cursor. It samples the queue rarely, saves
//! counts only and starts nothing.

use std::{
    fs::File,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harw_fsutil::open_dir_at;
use harw_protocol::uia::AssistantInstanceRef;
use harw_runtime::dod_watch::DodOwnerHandle;
use harw_session_host::{HostError, SessionHost, uia_catalog::PersonalUiaCatalog};
use tokio::{
    sync::watch,
    task::{AbortHandle, JoinHandle},
};

use super::{MountedInstance, STORE, load_profile};
use crate::{personal_uia_provision::open_private, personal_uia_workbench::setup::Source};

const INTERVAL: Duration = Duration::from_secs(20);
/// A crash or a host that already drains loses at most this much of the
/// measurements.
const MEASUREMENTS: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
pub(in crate::session_serve_remote) struct EventMount {
    home: PathBuf,
    remote: PathBuf,
    remote_state: Arc<File>,
    instances: Vec<MountedInstance>,
    catalog: Arc<PersonalUiaCatalog>,
    /// None without a mounted dispatcher, whose findings nobody could verify.
    dod_watch: Option<DodOwnerHandle>,
}

#[derive(Clone, Copy)]
enum Consumer {
    Notebook,
    Outreach,
    Work,
    Watches,
    Security,
    Reflection,
    Wakes,
    Measurements,
}

pub(in crate::session_serve_remote) struct EventDrivers {
    notebook: JoinHandle<()>,
    outreach: JoinHandle<()>,
    work: JoinHandle<()>,
    watches: JoinHandle<()>,
    security: JoinHandle<()>,
    reflection: JoinHandle<()>,
    wakes: JoinHandle<()>,
    measurements: JoinHandle<()>,
}

impl EventMount {
    pub(super) fn new(
        home: &Path,
        remote: &Path,
        remote_state: File,
        instances: &[MountedInstance],
        catalog: Arc<PersonalUiaCatalog>,
    ) -> Self {
        Self {
            home: home.into(),
            remote: remote.into(),
            remote_state: Arc::new(remote_state),
            instances: instances.into(),
            catalog,
            dod_watch: None,
        }
    }

    pub(super) fn with_dod_watch(mut self, owner: Option<DodOwnerHandle>) -> Self {
        self.dod_watch = owner;
        self
    }

    pub(in crate::session_serve_remote) fn start(
        self,
        host: Arc<SessionHost>,
        shutdown: watch::Receiver<bool>,
        listener: AbortHandle,
    ) -> EventDrivers {
        crate::personal_uia_metrics::watch();
        let mount = Arc::new(self);
        let start = |consumer| {
            tokio::spawn(Arc::clone(&mount).drive(
                Arc::clone(&host),
                shutdown.clone(),
                listener.clone(),
                consumer,
            ))
        };
        EventDrivers {
            notebook: start(Consumer::Notebook),
            outreach: start(Consumer::Outreach),
            work: start(Consumer::Work),
            watches: start(Consumer::Watches),
            security: start(Consumer::Security),
            reflection: start(Consumer::Reflection),
            wakes: start(Consumer::Wakes),
            measurements: tokio::spawn(Arc::clone(&mount).measure(
                Arc::clone(&host),
                shutdown.clone(),
                listener.clone(),
            )),
        }
    }

    // Reopening an active profile after an edit must not cause an old timer
    // to start work in a different home, store, or host epoch.
    pub(in crate::session_serve_remote) fn active(
        &self,
        host: &SessionHost,
    ) -> Result<Vec<AssistantInstanceRef>, HostError> {
        let name = harw_home::active_profile_name(&self.home);
        if super::super::remote_state_dir_for_profile(&self.home, &name)
            .map_err(|_| HostError::Revoked)?
            != self.remote
        {
            return Err(HostError::Revoked);
        }
        let remote = open_private(&self.remote)?;
        let current = remote.metadata()?;
        let pinned = self.remote_state.metadata()?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
            return Err(HostError::Revoked);
        }
        let roster = load_profile(&remote)?;
        let root = open_private(&self.remote.join(STORE))?;
        let directory = open_dir_at(root.as_fd(), Path::new("catalog"))?;
        if !self.catalog.same_directory(&directory)? {
            return Err(HostError::Revoked);
        }
        let mut active = Vec::new();
        for mounted in &self.instances {
            let instance = &mounted.instance;
            if !host.admits_owner_epoch(instance.coordinator.epoch) {
                return Err(HostError::Revoked);
            }
            let Some(slot) = roster.slot(&instance.key) else {
                continue;
            };
            let current = slot.open_root(&root, &instance.key)?.metadata()?;
            let pinned = mounted.instance_state.metadata()?;
            if (current.dev(), current.ino()) == (pinned.dev(), pinned.ino())
                && self
                    .catalog
                    .read_for_coordinator(instance)?
                    .is_some_and(|record| {
                        record.is_active()
                            && record.definition == mounted.record.definition
                            && record.canonical_session == mounted.record.canonical_session
                    })
            {
                active.push(instance.clone());
            }
        }
        Ok(active)
    }

    /// Save the rest once after the last tick. A draining host or a revoked
    /// epoch has no active instance, and then nothing is written.
    async fn measure(
        self: Arc<Self>,
        host: Arc<SessionHost>,
        shutdown: watch::Receiver<bool>,
        listener: AbortHandle,
    ) {
        Arc::clone(&self)
            .drive(
                Arc::clone(&host),
                shutdown,
                listener,
                Consumer::Measurements,
            )
            .await;
        let last = tokio::task::spawn_blocking(move || {
            if let Ok(instances) = self.active(&host) {
                let _ = crate::personal_uia_metrics::save(&self.remote, &self.catalog, &instances);
            }
        });
        // Losing one interval of measurements needs no report.
        let _ = last.await;
    }

    async fn drive(
        self: Arc<Self>,
        host: Arc<SessionHost>,
        mut shutdown: watch::Receiver<bool>,
        listener: AbortHandle,
        consumer: Consumer,
    ) {
        let mut failed = false;
        if matches!(consumer, Consumer::Watches) {
            // Half a beat behind the others, so that the work notice usually
            // comes first and the notebook is free.
            tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                () = tokio::time::sleep(INTERVAL / 2) => {},
            }
        }
        while !*shutdown.borrow() && !host.is_draining() && !listener.is_finished() {
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                () = tokio::time::sleep(consumer.interval()) => {},
            }
            let current = Arc::clone(&self);
            let owner = Arc::clone(&host);
            let active = tokio::task::spawn_blocking(move || current.active(&owner)).await;
            if *shutdown.borrow()
                || shutdown.has_changed().is_err()
                || host.is_draining()
                || listener.is_finished()
            {
                return;
            }
            let ok = match active {
                Ok(Ok(instances)) if instances.is_empty() => true,
                Ok(Ok(instances)) => self.tick(&host, consumer, instances).await,
                _ => false,
            };
            if !ok && !failed {
                // Details may contain private notebook items or recipients.
                tracing::warn!(
                    component = consumer.name(),
                    "Personal UIA event processing unavailable"
                );
            } else if ok && failed {
                tracing::info!(
                    component = consumer.name(),
                    "Personal UIA event processing recovered"
                );
            }
            failed = !ok;
        }
    }

    async fn tick(
        self: &Arc<Self>,
        host: &Arc<SessionHost>,
        consumer: Consumer,
        instances: Vec<AssistantInstanceRef>,
    ) -> bool {
        match consumer {
            Consumer::Notebook => {
                crate::personal_uia_workbench::tick(&self.home, &self.remote, host, &instances)
                    .await
                    .is_ok()
            }
            Consumer::Outreach => {
                let mount = Arc::clone(self);
                let host = Arc::clone(host);
                tokio::task::spawn_blocking(move || {
                    crate::personal_uia_outreach::tick(
                        &mount.home,
                        &host,
                        &mount.remote,
                        &instances,
                    )
                })
                .await
                .is_ok_and(|result| result.is_ok())
            }
            Consumer::Work => {
                let mount = Arc::clone(self);
                let host = Arc::clone(host);
                tokio::task::spawn_blocking(move || {
                    crate::personal_uia_outreach::notices::report_work(
                        &mount.home,
                        &host,
                        &mount.remote,
                        &mount.catalog,
                        &instances,
                    )
                })
                .await
                .is_ok_and(|result| result.is_ok())
            }
            Consumer::Watches => {
                let mount = Arc::clone(self);
                let host = Arc::clone(host);
                tokio::task::spawn_blocking(move || {
                    Source::watch_tick(
                        &mount.home,
                        &host,
                        &mount.remote,
                        &mount.catalog,
                        &instances,
                    )
                })
                .await
                .is_ok_and(|result| result.is_ok())
            }
            Consumer::Security => {
                let mount = Arc::clone(self);
                let host = Arc::clone(host);
                tokio::task::spawn_blocking(move || {
                    crate::personal_uia_outreach::notices::report_security(
                        &mount.home,
                        &host,
                        &mount.remote,
                        &mount.catalog,
                        mount.dod_watch.as_ref(),
                        &instances,
                    )
                })
                .await
                .is_ok_and(|result| result.is_ok())
            }
            Consumer::Reflection => {
                let mount = Arc::clone(self);
                let host = Arc::clone(host);
                tokio::task::spawn_blocking(move || {
                    Source::reflection_tick(
                        &mount.home,
                        &host,
                        &mount.remote,
                        &mount.catalog,
                        &instances,
                    )
                })
                .await
                .is_ok_and(|result| result.is_ok())
            }
            Consumer::Wakes => Source::decision_tick(&self.home, host, &self.remote, &instances)
                .await
                .is_ok(),
            Consumer::Measurements => {
                let mount = Arc::clone(self);
                tokio::task::spawn_blocking(move || {
                    crate::personal_uia_metrics::sweep(&mount.remote, &mount.catalog, &instances)
                })
                .await
                .is_ok_and(|result| result.is_ok())
            }
        }
    }
}

impl Consumer {
    fn name(self) -> &'static str {
        match self {
            Self::Notebook => "notebook",
            Self::Outreach => "outreach",
            Self::Work => "work",
            Self::Watches => "watches",
            Self::Security => "security",
            Self::Reflection => "reflection",
            Self::Wakes => "wakes",
            Self::Measurements => "measurements",
        }
    }

    /// Each measurement sample is one write, the others mostly only look.
    fn interval(self) -> Duration {
        match self {
            Self::Measurements => MEASUREMENTS,
            _ => INTERVAL,
        }
    }
}

impl EventDrivers {
    pub(in crate::session_serve_remote) async fn join(self) {
        // Do not detach a started blocking write during listener shutdown.
        let (notebook, outreach, work, watches, security, reflection, wakes, measurements) = tokio::join!(
            self.notebook,
            self.outreach,
            self.work,
            self.watches,
            self.security,
            self.reflection,
            self.wakes,
            self.measurements
        );
        if notebook.is_err()
            || outreach.is_err()
            || work.is_err()
            || watches.is_err()
            || security.is_err()
            || reflection.is_err()
            || wakes.is_err()
            || measurements.is_err()
        {
            tracing::warn!("Personal UIA event task stopped unexpectedly");
        }
    }
}
