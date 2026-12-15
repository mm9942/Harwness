//! Reconcile explicitly approved UIA role changes independently of client
//! requests. A read, discovery or submit never edits the catalog.

use std::{
    fs::{self, File},
    io,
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

// A replacement, in-place edit or rollback to the old bytes invalidates an
// in-flight turn. Directory timestamps also cover atomic changes to other
// files in the catalog. At dispatch, resolve and compare the actual profile
// again, independently of these cheap change detectors.
#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    ctime: i64,
    nanos: i64,
    len: u64,
}

fn stamp(path: &Path) -> Result<Option<Stamp>, HostError> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() || info.is_dir() => Ok(Some(Stamp {
            dev: info.dev(),
            ino: info.ino(),
            ctime: info.ctime(),
            nanos: info.ctime_nsec(),
            len: info.len(),
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(HostError::Revoked),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Inputs {
    profile_name: String,
    files: Vec<(PathBuf, Option<Stamp>)>,
}

impl Inputs {
    fn read(home: &Path, profile: &Path, record: &PersonalUiaRecord) -> Result<Self, HostError> {
        let profile_name = harw_home::active_profile_name(home);
        if harw_home::profile_dir(home, &profile_name).map_err(|_| HostError::Revoked)? != profile {
            return Err(HostError::Revoked);
        }
        let policy = record.profile_policy.as_ref().ok_or(HostError::Revoked)?;
        let mut files = Vec::new();
        for layer in [home, profile] {
            for name in ["config.toml", "providers", "models"] {
                let path = layer.join(name);
                files.push((path.clone(), stamp(&path)?));
            }
            for id in policy.destinations.keys() {
                let name = format!("{id}.toml");
                if Path::new(&name).file_name() != Some(name.as_ref()) {
                    return Err(HostError::Revoked);
                }
                let path = layer.join("providers").join(name);
                files.push((path.clone(), stamp(&path)?));
            }
        }
        Ok(Self {
            profile_name,
            files,
        })
    }

    fn current(&self, home: &Path) -> bool {
        self.profile_name == harw_home::active_profile_name(home)
            && self
                .files
                .iter()
                .all(|(path, original)| stamp(path).is_ok_and(|new| &new == original))
    }
}

/// A fresh grant, different epoch or later provider choice cannot authorize
/// work built from this snapshot. No provider credentials are retained.
#[derive(Clone)]
pub(super) struct RouteGuard {
    home: PathBuf,
    remote: PathBuf,
    inputs: Inputs,
}

impl RouteGuard {
    pub(super) fn current(&self, record: &PersonalUiaRecord) -> bool {
        self.inputs.current(&self.home) && authorizes_follow(&self.remote, record)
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
    catalog: Arc<PersonalUiaCatalog>,
    routes: Arc<FleetSubmissions>,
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
    ) -> Option<Self> {
        let instances: Vec<_> = instances
            .iter()
            .filter(|mounted| mounted.record.profile_policy.is_some())
            .cloned()
            .collect();
        if instances.is_empty() {
            return None;
        }
        let watch = Self {
            home: home.into(),
            profile: profile.into(),
            remote_path: remote_path.into(),
            remote,
            instances,
            catalog,
            routes,
        };
        watch.refresh(host);
        Some(watch)
    }

    pub(in crate::session_serve_remote) fn start(
        self,
        host: Arc<SessionHost>,
        mut stop: watch::Receiver<bool>,
        listener: AbortHandle,
    ) -> Box<dyn std::any::Any + Send + Sync> {
        let task = tokio::spawn(async move {
            let inputs = Arc::new(self);
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                }
                if *stop.borrow() || listener.is_finished() || host.is_draining() {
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
        Box::new(RunningWatch(task))
    }

    fn refresh(&self, host: &SessionHost) {
        for entry in &self.instances {
            if host.is_draining() {
                return;
            }
            if self
                .routes
                .get(&entry.instance)
                .is_some_and(|slot| slot.still_mounted())
            {
                continue;
            }
            if self.refresh_one(host, entry).is_err() {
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
        let policy = current.profile_policy.as_ref().ok_or(HostError::Revoked)?;
        if current.profile_policy != mounted.record.profile_policy
            || current.definition != mounted.record.definition
            || current.canonical_session != mounted.record.canonical_session
        {
            return Err(HostError::Revoked);
        }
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
        )
        .map_err(|_| HostError::Revoked)?
        .ok_or(HostError::Revoked)?;
        if !submission.destination_current() {
            return Err(HostError::Revoked);
        }

        self.publish(host, mounted, &current, &next, &guard)?;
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
            host.with_live_owner_epoch(mounted.instance.coordinator.epoch, || {
                if !guard.inputs.current(&self.home) {
                    return Err(HostError::Revoked);
                }
                if current == next {
                    self.catalog.with_exact_records(&[current], || Ok(()))
                } else {
                    self.catalog
                        .compare_and_set(Some(current.config_revision), next)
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

struct RunningWatch(JoinHandle<()>);

impl Drop for RunningWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}
