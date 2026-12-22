//! Explicit persistent UIA presentation and history for the Client Onion inlet.

mod activity;
mod assigned;
mod events;
mod follow;
mod live;
#[cfg(test)]
mod permanent_owner_tests;
mod profile;
mod providers;
mod submission;
mod turn;
mod work_driver_activity;
pub(super) use assigned::AssignedRead;

pub(super) use events::EventDrivers;
pub(super) use follow::RunningWatch;
pub(crate) use profile::{FLEET_FILE, StoreSlot, load_profile};

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_at,
    open_dir_nofollow,
};
use harw_local_host::CatalogPersonalUiaPresentation;
use harw_node_listener::{DeviceRegistry, PersonalUiaSubmitPort};
use harw_node_transport::node_key_fingerprint;
use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantAvailability, AssistantCapability, AssistantCycleOffer, AssistantCycleStartReply,
        AssistantInstanceId, AssistantInstanceRef, AssistantOwnerWorkReference, AssistantScope,
        AssistantSubmitOutcome, AssistantSubmitRequest, CoordinatorRef,
    },
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    AssistantDeliveryGuard, AssistantDeviceGrant, AssistantGrantAuthority, AssistantSubmitHorizon,
    AssistantTrust, HostConnection, HostError, SessionHost,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use harw_session_store::TranscriptStore;
use harw_types::{NodeId, cancel::CancelToken};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    admin::membership::Registry,
    device_access::permanent_access_current,
    personal_uia_provision::{STORE, lock_current_remote, private_child},
};

pub(crate) const CONFIG_FILE: &str = "personal-uia-presentation.json";
const MAX_CONFIG_BYTES: u64 = 16 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) version: u8,
    pub(crate) owner: AssistantScope,
    pub(crate) instance: AssistantInstanceId,
}

#[derive(Clone)]
pub(super) struct MountedInstance {
    pub(super) instance: AssistantInstanceRef,
    pub(super) record: PersonalUiaRecord,
    pub(super) directory: PathBuf,
    instance_state: Arc<File>,
}

pub(super) struct MountedServices {
    pub(super) submit: Option<Arc<dyn PersonalUiaSubmitPort>>,
    pub(super) follow: Option<follow::ProfileWatch>,
    pub(super) events: Option<events::EventMount>,
    pub(super) assigned: Option<AssignedRead>,
    // The local fixture observes the exact services installed on this host.
    #[cfg(test)]
    pub(super) grants: Arc<dyn AssistantGrantAuthority>,
    #[cfg(test)]
    pub(super) presentation: Arc<CatalogPersonalUiaPresentation>,
}

pub(super) fn mount_services(
    host: &SessionHost,
    remote_dir: &Path,
    home: &Path,
    node: &NodeId,
    public_key: &[u8],
    membership: Arc<Registry>,
    dod_watch: Option<&harw_runtime::dod_watch::DodOwnerHandle>,
) -> Result<Option<MountedServices>, HostError> {
    let remote = File::from(open_dir_nofollow(remote_dir)?);
    ensure_owned_directory(&remote)?;
    let configured = load_profile(&remote)?;
    if configured.entries().next().is_none() {
        return Ok(None);
    }
    let policy = lock_current_remote(remote_dir, &remote).map_err(HostError::Storage)?;
    if load_profile(&remote)? != configured {
        return Err(unavailable());
    }
    let profile_name = harw_home::active_profile_name(home);
    if super::remote_state_dir_for_profile(home, &profile_name).map_err(|_| unavailable())?
        != remote_dir
    {
        return Err(unavailable());
    }
    let profile = harw_home::profile_dir(home, &profile_name).map_err(|_| unavailable())?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile.clone()])
        .map_err(|_| unavailable())?;
    let definitions = Arc::new(ConfigAgents::from_config(&config).map_err(|_| unavailable())?);
    let coordinator_key = node_key_fingerprint(public_key).ok_or_else(unavailable)?;
    let coordinator = CoordinatorRef {
        node: node.clone(),
        key_fingerprint: coordinator_key,
        epoch: NonZeroU64::new(host.epoch()).ok_or_else(unavailable)?,
    };

    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    ensure_owned_directory(&state)?;
    if state.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    let catalog = Arc::new(PersonalUiaCatalog::from_directory(open_dir_at(
        state.as_fd(),
        Path::new("catalog"),
    )?)?);
    let receiver_home = home.to_path_buf();
    catalog.install_custody_guard(move |record| {
        crate::personal_uia_lifecycle::hosted_here(&receiver_home, record)
    })?;
    let mut instances = Vec::new();
    let mut grants = HashMap::new();
    let mut transcripts = Vec::new();
    let mut transcript_paths_ready = true;
    let mut missing_record = false;
    for (key, slot) in configured.entries() {
        // A profile's roster belongs to the exact local issuer. Federation
        // requires a separate trust composition.
        if key.scope.issuer != *node || key.scope.issuer_key_fingerprint != coordinator_key {
            return Err(unavailable());
        }
        let instance = AssistantInstanceRef {
            key: key.clone(),
            coordinator: coordinator.clone(),
        };
        instance.validate().map_err(|_| unavailable())?;
        // Distinguish an absent record from a binding mismatch in one read.
        // Never install a grant, history reader or writer for an absent slot.
        // The remaining instances still share the normal atomic writer check.
        let Some(record) = catalog.read(key)? else {
            missing_record = true;
            tracing::warn!("Personal UIA catalog entry is absent, skipping this instance");
            continue;
        };
        if record.coordinator_node != coordinator.node
            || record.coordinator_key != coordinator.key_fingerprint
        {
            return Err(unavailable());
        }
        if !record.lifecycle.visible_at(coordinator.epoch)
            || !crate::personal_uia_lifecycle::hosted_here(home, &record)
        {
            continue;
        }
        let instance_state = slot.open_root(&state, key)?;
        let directory = remote_dir.join(STORE).join(slot.relative_root(key)?);
        let grant = PersonalUiaGrantStore::from_directory(
            open_dir_at(instance_state.as_fd(), Path::new("grants"))?,
            instance.clone(),
            membership.clone(),
        )?;
        if grants.insert(instance.clone(), grant).is_some() {
            return Err(unavailable());
        }
        if private_child(&instance_state, "transcripts").is_ok() {
            let store = Arc::new(TranscriptStore::new(&directory.join("transcripts")));
            transcripts.push((instance.clone(), store));
        } else {
            transcript_paths_ready = false;
        }
        instances.push(MountedInstance {
            instance,
            record,
            directory,
            instance_state: Arc::new(instance_state),
        });
    }

    if instances.is_empty() {
        // A volume in transit can have only released or retired entries.
        // Leave the gateway available for the next local Owner transition.
        return if missing_record {
            Err(unavailable())
        } else {
            Ok(None)
        };
    }
    let grants: Arc<dyn AssistantGrantAuthority> = Arc::new(FleetGrants {
        stores: grants,
        remote: remote_dir.to_owned(),
    });
    host.install_persistent_uia_admission(
        AssistantTrust {
            issuer: node.clone(),
            issuer_key_fingerprint: coordinator_key,
            coordinator: node.clone(),
            coordinator_key_fingerprint: coordinator_key,
        },
        Arc::clone(&grants),
    )?;
    let history_available = transcript_paths_ready
        && host
            .install_persistent_uia_writers(Arc::clone(&catalog), transcripts)
            .is_ok();
    if !history_available {
        tracing::warn!("Personal UIA history could not be mounted");
    }
    drop(policy);
    let mount = providers::Mount {
        host,
        home,
        profile: &profile,
        profile_name: &profile_name,
        remote_dir,
        remote: &remote,
        catalog: &catalog,
        membership: &membership,
        instances: &instances,
        dod_watch,
    };
    if history_available && activity::install(mount.host, mount.instances, mount.profile).is_err() {
        tracing::warn!("Personal UIA activity could not be mounted");
    }
    if history_available
        && crate::personal_uia_workbench::setup::install(
            mount.host,
            mount.home,
            mount.remote_dir,
            mount.remote,
            mount.profile_name,
            mount.sources(),
        )
        .is_err()
    {
        tracing::warn!("Personal UIA setup evidence could not be mounted");
    }
    if history_available
        && crate::personal_uia_memory::install_memory(
            mount.host,
            mount.home,
            mount.remote_dir,
            mount.remote,
            mount.profile_name,
            mount.sources(),
        )
        .is_err()
    {
        tracing::warn!("Personal UIA memory administration could not be mounted");
    }

    if history_available
        && crate::personal_uia_persona::learning::remote::install(
            mount.host,
            mount.home,
            mount.remote_dir,
            mount.remote,
            mount.profile_name,
            mount.catalog,
            mount.instances.iter().map(|mounted| {
                (
                    mounted.instance.clone(),
                    Arc::clone(&mounted.instance_state),
                    mounted.directory.clone(),
                )
            }),
        )
        .is_err()
    {
        tracing::warn!("Personal UIA learning review could not be mounted");
    }

    if history_available
        && crate::personal_uia_outreach::install(
            mount.host,
            mount.home,
            mount.remote_dir,
            mount.remote,
            mount.profile_name,
            mount.sources(),
        )
        .is_err()
    {
        tracing::warn!("Personal UIA contact preferences could not be mounted");
    }

    if history_available
        && work_driver_activity::install(
            mount.host,
            mount.instances,
            mount.profile,
            Arc::clone(mount.membership),
        )
        .is_err()
    {
        tracing::warn!("Personal UIA WorkDriver activity could not be mounted");
    }
    if history_available {
        providers::install(&mount);
    }

    let submissions = Arc::new(FleetSubmissions::new(
        &instances,
        history_available,
        home,
        remote_dir,
    )?);
    if history_available {
        let conversation = Arc::new(live::Provider {
            routes: Arc::clone(&submissions),
        });
        if host
            .install_persistent_uia_turn_live(conversation.clone())
            .is_err()
        {
            tracing::warn!("Personal UIA live view could not be mounted");
        }
        if host
            .install_persistent_uia_history_v2(conversation.clone())
            .is_err()
        {
            tracing::warn!("Personal UIA second history version could not be mounted");
        }
        if host.install_persistent_uia_submit_v2(conversation).is_err() {
            tracing::warn!("Personal UIA second submit version could not be mounted");
        }
    }
    let follow = if history_available {
        let routes = Arc::downgrade(&submissions);
        catalog.install_profile_route_guard(move |record| {
            routes
                .upgrade()
                .is_some_and(|routes| routes.current(record))
        })?;
        for mounted in instances
            .iter()
            .filter(|entry| entry.record.profile_policy.is_none() && entry.record.is_active())
        {
            match submission::Submission::open(
                home,
                &profile,
                &config,
                Arc::clone(&catalog),
                &mounted.instance,
                &mounted.record,
                mounted.recall_directory(),
                None,
                dod_watch.cloned(),
            ) {
                Ok(submission) => submissions.replace(&mounted.instance, submission)?,
                Err(_) => tracing::warn!("Personal UIA approved model route could not be mounted"),
            }
        }
        follow::ProfileWatch::mount(
            host,
            home,
            &profile,
            remote_dir,
            remote.try_clone()?,
            &instances,
            Arc::clone(&catalog),
            Arc::clone(&submissions),
            &config,
            dod_watch.cloned(),
        )
    } else {
        None
    };
    let available = Arc::clone(&submissions);
    let directories: HashMap<_, _> = instances
        .iter()
        .map(|mounted| {
            (
                mounted.instance.clone(),
                crate::personal_uia_memory::RecallDirectory::new(
                    mounted.directory.clone(),
                    Arc::clone(&mounted.instance_state),
                ),
            )
        })
        .collect();
    let events = history_available.then(|| {
        events::EventMount::new(home, remote_dir, remote, &instances, Arc::clone(&catalog))
    });
    let presentation = Arc::new(
        CatalogPersonalUiaPresentation::new(
            Arc::clone(&catalog),
            definitions,
            Arc::new(move |current, current_revision| {
                if available
                    .get(current)
                    .is_some_and(|slot| slot.ready(current_revision))
                {
                    AssistantAvailability::Available
                } else {
                    AssistantAvailability::Offline
                }
            }),
        )
        .with_history(history_available)
        .with_owner_persona(move |instance, record| {
            let directory = directories.get(instance).ok_or(HostError::NotFound)?;
            let snapshot = directory.current_persona(record)?;
            Ok((snapshot.fields.name().map(str::to_owned), snapshot.revision))
        }),
    );
    host.install_persistent_uia_presentation(presentation.clone())?;
    let assigned = events.as_ref().map(|mount| {
        AssignedRead::new(
            mount.clone(),
            remote_dir,
            catalog,
            grants.clone(),
            presentation.clone(),
        )
    });
    Ok(Some(MountedServices {
        assigned,
        submit: (follow.is_some() || submissions.has_active()).then_some(submissions as _),
        follow,
        events,
        #[cfg(test)]
        grants,
        #[cfg(test)]
        presentation,
    }))
}

struct FleetGrants {
    stores: HashMap<AssistantInstanceRef, PersonalUiaGrantStore>,
    remote: PathBuf,
}

impl FleetGrants {
    /// A grant until revocation works only for an Owner device, or with a
    /// stored permanent approval for exactly this device, key, assistant, grant
    /// revision and role. This takes no lock, so it can run inside the membership and
    /// grant guards. An unreadable registry is an error, not a missing grant.
    fn check_permanent_owner(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> Result<(), HostError> {
        match permanent_access_current(&self.remote, member, &instance.key, revision, expires_at) {
            Err(HostError::Revoked) if !self.registry_readable() => Err(HostError::Storage(
                "personal UIA device registry is unavailable".into(),
            )),
            result => result,
        }
    }

    /// Read only after a refusal, to name its cause. It never admits anything.
    fn registry_readable(&self) -> bool {
        DeviceRegistry::new(&self.remote)
            .scan_bounded(1024 * 1024)
            .is_ok_and(|scan| scan.rejected.is_empty())
    }
}

impl AssistantGrantAuthority for FleetGrants {
    fn mounted_instances(&self) -> Option<Vec<AssistantInstanceRef>> {
        // Only the already opened profile slots. Never scan the store or
        // accept a client-supplied path, owner scope or coordinator.
        (1..=harw_protocol::uia::MAX_PROFILE_ASSISTANTS)
            .contains(&self.stores.len())
            .then(|| self.stores.keys().cloned().collect())
    }

    fn current_grant(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        let Some(store) = self.stores.get(instance) else {
            return Ok(None);
        };
        let Some(grant) = store.current_grant(instance, member)? else {
            return Ok(None);
        };
        // A downgraded device has no grant. Every delivery checks again.
        match self.check_permanent_owner(instance, member, grant.revision, grant.expires_at) {
            Ok(()) => Ok(Some(grant)),
            Err(HostError::Revoked) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn with_current_send(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        commit: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        self.stores
            .get(instance)
            .ok_or(HostError::Revoked)?
            .with_current_send(instance, member, revision, expires_at, &mut || {
                self.check_permanent_owner(instance, member, revision, expires_at)?;
                commit()
            })
    }

    fn with_current_delivery(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        capability: AssistantCapability,
        deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        self.stores
            .get(instance)
            .ok_or(HostError::Revoked)?
            .with_current_delivery(
                instance,
                member,
                revision,
                expires_at,
                capability,
                &mut || {
                    self.check_permanent_owner(instance, member, revision, expires_at)?;
                    deliver()
                },
            )
    }

    fn with_current_notebook_delivery(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        self.stores
            .get(instance)
            .ok_or(HostError::Revoked)?
            .with_current_notebook_delivery(instance, member, revision, expires_at, &mut || {
                self.check_permanent_owner(instance, member, revision, expires_at)?;
                deliver()
            })
    }
}

impl MountedInstance {
    fn require_pinned_directory(&self) -> Result<(), HostError> {
        let current = crate::personal_uia_provision::open_private(&self.directory)?.metadata()?;
        let pinned = self.instance_state.metadata()?;
        if (current.dev(), current.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(HostError::NotFound);
        }
        Ok(())
    }

    fn recall_directory(&self) -> crate::personal_uia_memory::RecallDirectory {
        crate::personal_uia_memory::RecallDirectory::new(
            self.directory.clone(),
            Arc::clone(&self.instance_state),
        )
    }
}

struct Slot {
    publication: std::sync::RwLock<Option<Arc<submission::Submission>>>,
    instance_state: Arc<File>,
    // Kept when a model route is replaced, so queued messages stay in order.
    live: Arc<live::Conversation>,
}

struct FleetSubmissions {
    slots: HashMap<AssistantInstanceRef, Arc<Slot>>,
    home: PathBuf,
    remote_dir: PathBuf,
}

impl FleetSubmissions {
    fn new(
        instances: &[MountedInstance],
        history: bool,
        home: &Path,
        remote_dir: &Path,
    ) -> Result<Self, HostError> {
        let slots = instances
            .iter()
            .filter(|_| history)
            .map(|entry| {
                let slot = Slot {
                    publication: std::sync::RwLock::default(),
                    instance_state: Arc::clone(&entry.instance_state),
                    live: Arc::new(live::Conversation::new()?),
                };
                Ok((entry.instance.clone(), Arc::new(slot)))
            })
            .collect::<Result<_, HostError>>()?;
        Ok(Self {
            slots,
            home: home.to_owned(),
            remote_dir: remote_dir.to_owned(),
        })
    }

    fn conversation(&self, instance: &AssistantInstanceRef) -> Option<Arc<live::Conversation>> {
        Some(Arc::clone(&self.slots.get(instance)?.live))
    }

    fn cycle_mount(
        &self,
        source: &AssistantOwnerWorkReference,
    ) -> Result<crate::personal_uia_cycle::device::Mount, PortError> {
        let slot = Arc::clone(self.slots.get(&source.instance).ok_or(PortError::Revoked)?);
        let selected = self.get(&source.instance).ok_or(PortError::Revoked)?;
        if !selected.ready(source.config_revision) {
            return Err(PortError::Revoked);
        }
        Ok(crate::personal_uia_cycle::device::Mount {
            home: self.home.clone(),
            remote_dir: self.remote_dir.clone(),
            instance_state: Arc::clone(&slot.instance_state),
            current: Box::new(move |record| {
                selected.current(record)
                    && selected.destination_current()
                    && slot.publication.read().is_ok_and(|value| {
                        value
                            .as_ref()
                            .is_some_and(|now| Arc::ptr_eq(now, &selected))
                    })
            }),
        })
    }

    fn has_active(&self) -> bool {
        self.slots
            .values()
            .any(|slot| slot.publication.read().is_ok_and(|value| value.is_some()))
    }

    fn get(&self, instance: &AssistantInstanceRef) -> Option<Arc<submission::Submission>> {
        self.slots.get(instance)?.publication.read().ok()?.clone()
    }

    // Only the coordinator writes the slots. Never hold a slot lock while
    // opening a model, doing catalog I/O or running a conversation.
    fn replace(
        &self,
        instance: &AssistantInstanceRef,
        next: Option<submission::Submission>,
    ) -> Result<(), HostError> {
        let slot = self.slots.get(instance).ok_or(HostError::Revoked)?;
        let previous = std::mem::replace(
            &mut *slot.publication.write().map_err(|_| HostError::Revoked)?,
            next.map(Arc::new),
        );
        drop(previous);
        Ok(())
    }

    fn current(&self, record: &PersonalUiaRecord) -> bool {
        self.slots
            .keys()
            .find(|instance| instance.key == record.instance)
            .and_then(|instance| self.get(instance))
            .is_some_and(|slot| slot.current(record))
    }
}

impl PersonalUiaSubmitPort for FleetSubmissions {
    fn cycle_start_available(&self) -> bool {
        self.has_active()
    }

    fn cycle_preview(
        &self,
        connection: Arc<HostConnection>,
        source: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, (AssistantCycleOffer, AssistantDeliveryGuard)> {
        Box::pin(async move { self.cycle_mount(&source)?.preview(connection, source).await })
    }

    fn cycle_start(
        &self,
        connection: Arc<HostConnection>,
        offer: AssistantCycleOffer,
    ) -> PortFuture<'_, (AssistantCycleStartReply, AssistantDeliveryGuard)> {
        Box::pin(async move {
            self.cycle_mount(&offer.source)?
                .start(connection, offer)
                .await
        })
    }

    fn submit(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmitOutcome> {
        self.submit_with_cancel(connection, horizon, request, CancelToken::new())
    }

    fn submit_with_cancel(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitRequest,
        cancel: CancelToken,
    ) -> PortFuture<'_, AssistantSubmitOutcome> {
        if horizon.instance().key.instance_id != request.instance_id {
            return Box::pin(async { Err(PortError::Revoked) });
        }
        let slot = self.get(horizon.instance());
        let conversation = self.conversation(horizon.instance());
        Box::pin(async move {
            let (Some(submission), Some(conversation)) = (slot, conversation) else {
                return Ok(AssistantSubmitOutcome::RefreshRequired);
            };
            let admission = connection
                .admit_persistent_uia(request.instance_id, AssistantCapability::SendMessage)
                .await?;
            if admission.instance() != horizon.instance() {
                return Err(PortError::Revoked);
            }
            let purpose = crate::personal_uia_persona::checked_purpose(&request.text)
                .ok_or_else(|| PortError::Protocol("invalid personal UIA purpose".into()))?;
            let owner =
                live::Owner::new(&horizon.instance().key, &connection, &request.request_id)?;
            // This version never waits behind another message.
            let turn = conversation
                .begin(owner, &cancel)
                .ok_or_else(|| PortError::Busy("personal UIA already composing".into()))?;
            let message = submission::Message {
                request_id: request.request_id,
                text: request.text,
                config_revision: request.config_revision,
                purpose,
                learn: true,
            };
            let end = submission
                .compose(
                    connection,
                    admission,
                    horizon,
                    turn,
                    message,
                    cancel.clone(),
                )
                .await?;
            // After a stop, `RefreshRequired` promises that no reply was
            // committed. An uncertain end must not confirm it.
            match end {
                live::TurnEnd::Committed {
                    user_message,
                    assistant_message,
                } => Ok(AssistantSubmitOutcome::Completed {
                    user_message,
                    assistant_message,
                }),
                live::TurnEnd::Stopped { .. } | live::TurnEnd::Failed { .. } => {
                    Ok(AssistantSubmitOutcome::RefreshRequired)
                }
                live::TurnEnd::RefreshRequired if cancel.is_cancelled() => Err(
                    PortError::Transport("personal UIA turn outcome is uncertain".into()),
                ),
                live::TurnEnd::RefreshRequired => Ok(AssistantSubmitOutcome::RefreshRequired),
            }
        })
    }
}

pub(crate) fn load_config(remote: &File) -> Result<Option<Config>, HostError> {
    let file = match open_beneath(
        remote.as_fd(),
        Path::new(CONFIG_FILE),
        OpenMode::read_only(),
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(unavailable());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| unavailable())
}

fn unavailable() -> HostError {
    HostError::Storage("personal UIA presentation configuration is unavailable".into())
}
