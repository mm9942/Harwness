//! Reconcile explicitly approved UIA role changes independently of client
//! requests. A read, discovery or submit never edits the catalog.

use std::{
    collections::HashMap,
    fs::File,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_session_host::{
    HostError, SessionHost,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::AssistantMembershipGate as _,
};
use tokio::{
    sync::watch,
    task::{AbortHandle, JoinHandle},
};

use super::{
    FleetSubmissions, MountedInstance, Registry, STORE, load_profile, lock_current_remote,
    submission::Submission,
};
use crate::personal_uia_model::{authorizes_follow, followed_selection};

mod inputs;
use inputs::Inputs;

/// A fresh grant, different epoch or later provider choice cannot authorize
/// work built from this snapshot. No provider credentials are retained.
#[derive(Clone)]
pub(super) struct RouteGuard {
    home: PathBuf,
    remote: PathBuf,
    inputs: Inputs,
}

impl RouteGuard {
    /// The writer checks this original snapshot under its existing policy
    /// locks. The mounted catalog gate separately verifies membership.
    pub(super) fn inputs_current(&self) -> bool {
        self.inputs.current(&self.home)
    }

    pub(super) fn current(&self, record: &PersonalUiaRecord) -> bool {
        self.inputs_current() && authorizes_follow(&self.remote, record)
    }

    pub(super) fn matches(
        &self,
        record: &PersonalUiaRecord,
        config: &harw_config::ResolvedConfig,
    ) -> bool {
        record.profile_policy.as_ref().is_some_and(|policy| {
            followed_selection(config, policy)
                .is_ok_and(|model| Some(&model.route) == record.model_route.as_ref())
        }) && self.current(record)
    }
}

pub(in crate::session_serve_remote) struct ProfileWatch {
    home: PathBuf,
    profile: PathBuf,
    remote_path: PathBuf,
    remote: File,
    instances: Vec<MountedInstance>,
    fixed_destinations: HashMap<harw_types::ProviderId, harw_types::ContentDigest>,
    catalog: Arc<PersonalUiaCatalog>,
    routes: Arc<FleetSubmissions>,
    dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
    // The synchronous mount refresh runs before the listener is activated.
    ingress: Option<WatchIngress>,
}

struct WatchIngress {
    shutdown: watch::Receiver<bool>,
    listener: AbortHandle,
    stop: watch::Receiver<bool>,
    #[cfg(test)]
    pause: PublishPause,
}

impl WatchIngress {
    fn stopped(&self) -> bool {
        self.listener.is_finished()
            || self.shutdown.has_changed().is_err()
            || *self.shutdown.borrow()
            || self.stop.has_changed().is_err()
            || *self.stop.borrow()
    }
}

impl ProfileWatch {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn mount(
        host: &SessionHost,
        home: &Path,
        profile: &Path,
        remote_path: &Path,
        remote: File,
        instances: &[MountedInstance],
        catalog: Arc<PersonalUiaCatalog>,
        routes: Arc<FleetSubmissions>,
        config: &harw_config::ResolvedConfig,
        dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
    ) -> Option<Self> {
        let instances: Vec<_> = instances
            .iter()
            .filter(|mounted| mounted.record.model_route.is_some())
            .cloned()
            .collect();
        if instances.is_empty() {
            return None;
        }
        let fixed_destinations = instances
            .iter()
            .filter(|entry| entry.record.profile_policy.is_none())
            .filter_map(|entry| entry.record.model_route.as_ref())
            .filter_map(|route| {
                let approved =
                    crate::personal_uia_model::profile_destination(config, route.provider.as_str())
                        .ok()?;
                Some((route.provider.clone(), approved))
            })
            .collect();
        let watch = Self {
            home: home.into(),
            profile: profile.into(),
            remote_path: remote_path.into(),
            remote,
            instances,
            fixed_destinations,
            catalog,
            routes,
            dod_watch,
            ingress: None,
        };
        watch.refresh(host);
        Some(watch)
    }

    pub(in crate::session_serve_remote) fn start(
        mut self,
        host: Arc<SessionHost>,
        mut shutdown: watch::Receiver<bool>,
        listener: AbortHandle,
    ) -> RunningWatch {
        let (stop, mut stopped) = watch::channel(false);
        #[cfg(test)]
        let pause = PublishPause::default();
        self.ingress = Some(WatchIngress {
            shutdown: shutdown.clone(),
            listener,
            stop: stopped.clone(),
            #[cfg(test)]
            pause: Arc::clone(&pause),
        });
        let task = tokio::spawn(async move {
            let inputs = Arc::new(self);
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = stopped.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                }
                if inputs.stopped() || host.is_draining() {
                    break;
                }
                let controller = Arc::clone(&inputs);
                let current = Arc::clone(&host);
                if tokio::task::spawn_blocking(move || controller.refresh(&current))
                    .await
                    .is_err()
                {
                    tracing::warn!("Personal UIA profile reconciliation stopped");
                    break;
                }
            }
        });
        RunningWatch {
            stop,
            task,
            #[cfg(test)]
            pause,
        }
    }

    fn stopped(&self) -> bool {
        self.ingress.as_ref().is_some_and(WatchIngress::stopped)
    }

    fn refresh(&self, host: &SessionHost) {
        for entry in &self.instances {
            if self.stopped() || host.is_draining() {
                return;
            }
            if self
                .routes
                .get(&entry.instance)
                .is_some_and(|slot| slot.still_mounted())
            {
                continue;
            }
            if self.refresh_one(host, entry).is_err() && !self.stopped() {
                // A failed selection only closes the sender for this instance.
                // History, receipts and the rest of the fleet remain available.
                let _ = self.routes.replace(&entry.instance, None);
            }
        }
    }

    fn refresh_one(&self, host: &SessionHost, mounted: &MountedInstance) -> Result<(), HostError> {
        let current = self
            .catalog
            .read_for_coordinator(&mounted.instance)?
            .ok_or(HostError::Revoked)?;
        if !current.is_active()
            || !current.same_route_authority(&mounted.record)
            || !crate::personal_uia_lifecycle::hosted_here(&self.home, &current)
            || current.definition != mounted.record.definition
            || current.canonical_session != mounted.record.canonical_session
        {
            return Err(HostError::Revoked);
        }
        let Some(policy) = &current.profile_policy else {
            return self.resume_fixed(host, mounted, &current);
        };
        let guard = RouteGuard {
            home: self.home.clone(),
            remote: self.remote_path.clone(),
            inputs: Inputs::read(&self.home, &self.profile, &current)?,
        };
        if !guard.current(&current) {
            return Err(HostError::Revoked);
        }
        let config = harw_config::discover_config(&[self.home.clone(), self.profile.clone()])
            .map_err(|_| HostError::Revoked)?;
        let choice = followed_selection(&config, policy).map_err(|_| HostError::Revoked)?;
        let mut next = current.clone();
        if next.model_route.as_ref() != Some(&choice.route) {
            next.config_revision = current
                .config_revision
                .checked_add(1)
                .ok_or(HostError::Revoked)?;
            next.model_route = Some(choice.route);
        }
        // Model and credential resolution must not run inside any host,
        // membership, catalog or transcript lock.
        let submission = Submission::open(
            &self.home,
            &self.profile,
            &config,
            Arc::clone(&self.catalog),
            &mounted.instance,
            &next,
            mounted.recall_directory(),
            Some(guard.clone()),
            self.dod_watch.clone(),
        )
        .map_err(|_| HostError::Revoked)?
        .ok_or(HostError::Revoked)?;
        if !submission.destination_current() {
            return Err(HostError::Revoked);
        }

        #[cfg(test)]
        if let Some(ingress) = &self.ingress {
            let pause = ingress.pause.lock().map_err(|_| HostError::Revoked)?.take();
            if let Some((entered, resume)) = pause {
                let _ = entered.send(());
                let _ = resume.blocking_recv();
            }
        }
        self.publish(host, mounted, &current, &next, &guard)?;
        if self.stopped() {
            return Err(HostError::Revoked);
        }
        self.routes.replace(&mounted.instance, Some(submission))
    }

    // A resumed fixed route has a fresh catalog revision, but must still
    // resolve to the original endpoint. An operator changing the provider
    // or route must explicitly remount it.
    fn resume_fixed(
        &self,
        host: &SessionHost,
        mounted: &MountedInstance,
        current: &PersonalUiaRecord,
    ) -> Result<(), HostError> {
        let route = current.model_route.as_ref().ok_or(HostError::Revoked)?;
        if mounted.record.model_route.as_ref() != Some(route)
            || current.config_revision <= mounted.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        let config = harw_config::discover_config(&[self.home.clone(), self.profile.clone()])
            .map_err(|_| HostError::Revoked)?;
        let actual =
            crate::personal_uia_model::profile_destination(&config, route.provider.as_str())
                .map_err(|_| HostError::Revoked)?;
        if self.fixed_destinations.get(&route.provider) != Some(&actual) {
            return Err(HostError::Revoked);
        }
        let submission = Submission::open(
            &self.home,
            &self.profile,
            &config,
            Arc::clone(&self.catalog),
            &mounted.instance,
            current,
            mounted.recall_directory(),
            None,
            self.dod_watch.clone(),
        )
        .map_err(|_| HostError::Revoked)?
        .ok_or(HostError::Revoked)?;
        let _policy =
            lock_current_remote(&self.remote_path, &self.remote).map_err(HostError::Storage)?;
        self.verify_mount(mounted)?;
        host.with_live_catalog_epoch(mounted.instance.coordinator.epoch, || {
            self.catalog.with_exact_records(&[current], || {
                if self.stopped() {
                    return Err(HostError::Revoked);
                }
                Ok(())
            })
        })
        .ok_or(HostError::Revoked)??;
        self.routes.replace(&mounted.instance, Some(submission))
    }

    fn publish(
        &self,
        host: &SessionHost,
        mounted: &MountedInstance,
        current: &PersonalUiaRecord,
        next: &PersonalUiaRecord,
        guard: &RouteGuard,
    ) -> Result<(), HostError> {
        let _policy =
            lock_current_remote(&self.remote_path, &self.remote).map_err(HostError::Storage)?;
        self.verify_mount(mounted)?;
        let policy = current.profile_policy.as_ref().ok_or(HostError::Revoked)?;
        let registry = Registry::open(self.remote_path.clone()).map_err(HostError::Storage)?;
        let member = registry
            .owner_provisioning_membership(&policy.owner_device)
            .map_err(|_| HostError::Revoked)?;
        if member.user_id != current.instance.scope.user_id
            || member.tenant != current.instance.scope.tenant
            || member.issued_revision != policy.membership_revision
        {
            return Err(HostError::Revoked);
        }
        registry.with_current_member(&member, &mut || {
            host.with_live_catalog_epoch(mounted.instance.coordinator.epoch, || {
                if !guard.inputs.current(&self.home) || self.stopped() {
                    return Err(HostError::Revoked);
                }
                if current == next {
                    self.catalog.with_exact_records(&[current], || Ok(()))
                } else {
                    self.catalog.try_replace_profile_route(current, next)
                }
            })
            .ok_or(HostError::Revoked)?
        })
    }

    fn verify_mount(&self, mounted: &MountedInstance) -> Result<(), HostError> {
        let key = &mounted.instance.key;
        let slot = load_profile(&self.remote)?
            .slot(key)
            .ok_or(HostError::Revoked)?;
        let state = open_dir_at(self.remote.as_fd(), Path::new(STORE))?;
        ensure_owned_directory(&state)?;
        let catalog = open_dir_at(state.as_fd(), Path::new("catalog"))?;
        let instance = slot.open_root(&state, key)?.metadata()?;
        let pinned = mounted.instance_state.metadata()?;
        if state.metadata()?.mode() & 0o077 != 0
            || (instance.dev(), instance.ino()) != (pinned.dev(), pinned.ino())
            || !self.catalog.same_directory(&catalog)?
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(in crate::session_serve_remote) struct RunningWatch {
    // Dropping the sole sender also invalidates a detached blocking refresh.
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    #[cfg(test)]
    pause: PublishPause,
}

impl RunningWatch {
    pub(in crate::session_serve_remote) async fn stop_and_join(self) {
        self.stop.send_replace(true);
        // Aborting this task would detach an already running spawn_blocking.
        if let Err(error) = self.task.await {
            tracing::warn!(%error, "Personal UIA profile watch failed");
        }
    }

    #[cfg(test)]
    pub(in crate::session_serve_remote) fn pause_next_publish(
        &self,
    ) -> Result<PublishSignals, HostError> {
        let (entered, waiting) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *self.pause.lock().map_err(|_| HostError::Revoked)? = Some((entered, resume));
        Ok((waiting, release, self.stop.subscribe()))
    }
}

#[cfg(test)]
use tokio::sync::oneshot;

#[cfg(test)]
type PublishPause = Arc<std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

#[cfg(test)]
type PublishSignals = (
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
    watch::Receiver<bool>,
);

#[cfg(test)]
#[tokio::test]
async fn profile_watch_requires_live_listener_and_open_stop_channels() {
    let (close, closed) = oneshot::channel();
    let listener = tokio::spawn(async move {
        let _ = closed.await;
    });
    let (shutdown, ingress_stop) = watch::channel(false);
    let (stop, watch_stop) = watch::channel(false);
    let mut ingress = WatchIngress {
        shutdown: ingress_stop,
        listener: listener.abort_handle(),
        stop: watch_stop,
        pause: PublishPause::default(),
    };
    assert!(!ingress.stopped());
    drop(stop);
    assert!(ingress.stopped());
    let (_stop, watch_stop) = watch::channel(false);
    ingress.stop = watch_stop;
    assert!(!ingress.stopped());
    drop(shutdown);
    assert!(ingress.stopped());
    let (_shutdown, ingress_stop) = watch::channel(false);
    ingress.shutdown = ingress_stop;
    assert!(!ingress.stopped());
    let _ = close.send(());
    assert!(listener.await.is_ok());
    assert!(ingress.stopped());
}
