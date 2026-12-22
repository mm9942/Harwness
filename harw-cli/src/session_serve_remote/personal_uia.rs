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
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read},
    num::{NonZeroU16, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    task::Poll,
    time::Duration,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_at,
    open_dir_nofollow,
};
use harw_local_host::CatalogPersonalUiaPresentation;
use harw_node_listener::{DeviceRegistry, PersonalUiaSubmitPort, RegistryIdentityMapper};
use harw_node_transport::node_key_fingerprint;
use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantAvailability, AssistantCapability, AssistantCycleOffer, AssistantCycleStartReply,
        AssistantInstanceId, AssistantInstanceRef, AssistantOwnerWorkReference,
        AssistantPresentationSnapshot, AssistantQueueChoice, AssistantScope,
        AssistantSubmitOutcome, AssistantSubmitProof, AssistantSubmitRequest,
        AssistantSubmitV2Outcome, AssistantSubmitV2Reply, AssistantSubmitV2Request, CoordinatorRef,
    },
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    AssistantDeliveryGuard, AssistantDeliveryScope, AssistantDeviceGrant, AssistantGrantAuthority,
    AssistantHistoryCursor, AssistantHistoryRole, AssistantHistoryV2Query, AssistantSendGate,
    AssistantSubmitHorizon, AssistantSubmitStatus, AssistantTrust, HostConfig, HostConnection,
    HostError, LOCAL_OWNER_DEVICE_PREFIX, SessionHost,
    approvals::MemoryApprovals,
    canonical_persistent_uia_user_message_id,
    driver::{CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome},
    membership::VerifiedUserMembership,
    replay::MemoryTranscripts,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::{PersonalUiaGrantStore, UNTIL_REVOKED},
};
use harw_session_store::TranscriptStore;
use harw_types::{
    ContentDigest, ItemId, NodeId, SessionId,
    cancel::{CancelReason, CancelToken},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::watch,
    task::{AbortHandle, JoinHandle, JoinSet},
    time::{Instant, sleep, timeout, timeout_at},
};

use crate::{
    admin::membership::Registry,
    device_access::permanent_access_current,
    personal_uia_grant::Target,
    personal_uia_local_access::{
        ClientLease, DIRECTORY, GatewayLease, LocalAccess, LocalReceipt, LocalReply, LocalRequest,
        LocalRole, LocalRow, LocalStatus, Origin, Refusal, SOCKET, Verified, WIRE_VERSION, Wire,
        known_origins, remember_origin, reply_frame,
    },
    personal_uia_provision::{STORE, lock_current_remote, open_private, private_child},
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
    /// The conversation for the owner on this server. Present only with a
    /// mounted history. It stays closed until [`LocalMount::start`].
    pub(super) local: Option<LocalMount>,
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
    let key = node_key_fingerprint(public_key).ok_or_else(unavailable)?;
    mount_with_key(host, remote_dir, home, node, key, membership, dod_watch)
}

/// The same services for a caller which already verified the key of this node.
fn mount_with_key(
    host: &SessionHost,
    remote_dir: &Path,
    home: &Path,
    node: &NodeId,
    coordinator_key: [u8; 32],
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
    let local = LocalAccess::new(
        remote_dir,
        &profile_name,
        Arc::clone(&membership),
        (node.clone(), coordinator_key),
    );
    let grants: Arc<dyn AssistantGrantAuthority> = Arc::new(LocalGrants {
        fleet: FleetGrants {
            stores: grants,
            remote: remote_dir.to_owned(),
        },
        local: local.clone(),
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
            .with_dod_watch(dod_watch.cloned())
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
    let local = if !history_available {
        None
    } else if host
        .install_persistent_uia_local(Arc::new(local.clone()))
        .is_ok()
    {
        Some(LocalMount {
            access: local,
            instances: instances
                .iter()
                .map(|mounted| mounted.instance.clone())
                .collect(),
        })
    } else {
        tracing::warn!("Local Personal UIA access could not be mounted");
        None
    };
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
        local,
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

/// Grants of enrolled devices and of the owner on this server. The device name
/// selects one side, and only this side decides.
struct LocalGrants {
    fleet: FleetGrants,
    local: LocalAccess,
}

impl LocalGrants {
    /// Exactly the rights to read the conversation and to write in it.
    const RIGHTS: [AssistantCapability; 3] = [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
    ];

    fn is_local(member: &VerifiedUserMembership) -> bool {
        member
            .device
            .as_str()
            .starts_with(LOCAL_OWNER_DEVICE_PREFIX)
    }

    fn with_local(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if expires_at != UNTIL_REVOKED || !self.fleet.stores.contains_key(instance) {
            return Err(HostError::Revoked);
        }
        self.local
            .while_current(&instance.key, revision, member, effect)
    }
}

impl AssistantGrantAuthority for LocalGrants {
    fn mounted_instances(&self) -> Option<Vec<AssistantInstanceRef>> {
        self.fleet.mounted_instances()
    }

    fn current_grant(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        if !Self::is_local(member) {
            return self.fleet.current_grant(instance, member);
        }
        let current = self.local.verified()?.filter(|current| {
            current.proof.instance == instance.key
                && current.proof.member == *member
                && self.fleet.stores.contains_key(instance)
        });
        Ok(current.map(|current| AssistantDeviceGrant {
            instance: instance.clone(),
            member: member.clone(),
            revision: current.revision,
            expires_at: UNTIL_REVOKED,
            capabilities: Self::RIGHTS.to_vec(),
            settings_scope: None,
            lifecycle_scope: None,
        }))
    }

    fn with_current_send(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        commit: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if Self::is_local(member) {
            self.with_local(instance, member, revision, expires_at, commit)
        } else {
            self.fleet
                .with_current_send(instance, member, revision, expires_at, commit)
        }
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
        if !Self::is_local(member) {
            return self.fleet.with_current_delivery(
                instance, member, revision, expires_at, capability, deliver,
            );
        }
        if !Self::RIGHTS.contains(&capability) {
            return Err(HostError::Revoked);
        }
        self.with_local(instance, member, revision, expires_at, deliver)
    }

    fn with_current_notebook_delivery(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if Self::is_local(member) {
            return Err(HostError::Revoked);
        }
        self.fleet
            .with_current_notebook_delivery(instance, member, revision, expires_at, deliver)
    }
}

/// Local connections at the same time.
const LOCAL_VISITS: usize = 4;
const LOCAL_FIRST_FRAME: Duration = Duration::from_secs(5);
/// Bound of one reply, however slowly the client reads.
const LOCAL_DELIVERY: Duration = Duration::from_secs(10);
const LOCAL_RECHECK: Duration = Duration::from_secs(1);
const LOCAL_PAUSE: Duration = Duration::from_millis(5);
/// A cancelled turn gets this long to record how it ended.
const LOCAL_TURN_END: Duration = Duration::from_secs(20);
const LOCAL_EPOCH_CHECK: Duration = Duration::from_millis(500);
const LOCAL_PAGE: u16 = 16;
const LOCAL_CURSORS: usize = 16;

type Serving = Arc<dyn Fn() -> bool + Send + Sync>;

/// What a local connection needs of the mounted services.
#[derive(Clone)]
pub(super) struct LocalMount {
    access: LocalAccess,
    instances: Arc<[AssistantInstanceRef]>,
}

impl LocalMount {
    /// Open the private socket of a running gateway. Without the lease another
    /// process could host the conversation, so nothing is opened. A failure is
    /// reported and leaves the gateway running.
    pub(super) fn start(
        self,
        host: Arc<SessionHost>,
        shutdown: watch::Receiver<bool>,
        listener: AbortHandle,
        lease: &Option<GatewayLease>,
    ) -> Option<LocalService> {
        lease.as_ref()?;
        let (socket, path, id) = match bind_local(self.access.remote_dir()) {
            Ok(bound) => bound,
            Err(reason) => {
                tracing::warn!(reason, "Local Personal UIA access is unavailable");
                return None;
            }
        };
        let desk = LocalDesk {
            host,
            mount: self,
            serving: Arc::new(move || {
                !listener.is_finished() && shutdown.has_changed().is_ok() && !*shutdown.borrow()
            }),
        };
        Some(LocalService {
            task: tokio::spawn(serve_local(socket, desk)),
            path,
            socket: id,
        })
    }
}

/// Dropping it ends every local connection and removes its own socket.
pub(super) struct LocalService {
    task: JoinHandle<()>,
    path: PathBuf,
    /// Device and inode of the socket this service created.
    socket: (u64, u64),
}

impl Drop for LocalService {
    fn drop(&mut self) {
        // The task holds the listener and with it the session host.
        self.task.abort();
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.socket)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The caller holds the lease, which proves that no gateway owns a socket left
/// here. The reasons contain no path.
fn bind_local(remote_dir: &Path) -> Result<(UnixListener, PathBuf, (u64, u64)), &'static str> {
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

    const PLACE: &str = "the directory is not private";
    const OPEN: &str = "the socket cannot be opened";
    let uid = rustix::process::geteuid().as_raw();
    open_private(remote_dir)
        .and_then(|remote| private_child(&remote, DIRECTORY))
        .map_err(|_| PLACE)?;
    let path = remote_dir.join(DIRECTORY).join(SOCKET);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => {
            std::fs::remove_file(&path).map_err(|_| OPEN)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(OPEN),
    }
    // A path which is too long for a socket also ends here.
    let listener = UnixListener::bind(&path).map_err(|_| OPEN)?;
    let meta = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| std::fs::symlink_metadata(&path))
        .map_err(|_| {
            let _ = std::fs::remove_file(&path);
            OPEN
        })?;
    Ok((listener, path, (meta.dev(), meta.ino())))
}

async fn serve_local(listener: UnixListener, desk: LocalDesk) {
    // Dropping the set ends the connections together with this task.
    let mut visits = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) if visits.len() < LOCAL_VISITS => {
                    visits.spawn(desk.clone().receive(stream));
                }
                Ok((stream, _)) => {
                    if own_peer(&stream).is_some() {
                        let refusal = Wire::new(stream);
                        let _ = timeout(LOCAL_RECHECK, refusal.refuse(Refusal::Busy)).await;
                    }
                }
                Err(_) => sleep(LOCAL_RECHECK).await,
            },
            Some(_) = visits.join_next(), if !visits.is_empty() => {}
        }
    }
}

/// The user on the other end, as the kernel knows it. Only the user of this
/// process is ever answered.
fn own_peer(stream: &UnixStream) -> Option<u32> {
    let uid = stream.peer_cred().ok()?.uid();
    (uid == rustix::process::geteuid().as_raw()).then_some(uid)
}

/// Every send and every reply is ordered with the device policy, like the
/// carrier of an enrolled device.
fn local_gate(remote_dir: &Path, live: Serving) -> AssistantSendGate {
    let mapper = RegistryIdentityMapper::new(remote_dir);
    Arc::new(move |effect: &mut dyn FnMut() -> Result<(), HostError>| {
        let _policy = mapper
            .try_lock_human_policy()
            .map_err(|_| HostError::Revoked)?;
        if !live() {
            return Err(HostError::Revoked);
        }
        effect()
    })
}

#[derive(Clone)]
struct LocalDesk {
    host: Arc<SessionHost>,
    mount: LocalMount,
    /// Whether the process still serves this host.
    serving: Serving,
}

/// Liveness of one connection. It ends with the connection, the process or
/// the permission, whichever comes first.
struct Alive {
    flag: Arc<watch::Sender<bool>>,
    task: JoinHandle<()>,
}

impl Alive {
    fn watch(desk: LocalDesk, opened: Verified) -> Self {
        let flag = Arc::new(watch::channel(true).0);
        let ended = Arc::clone(&flag);
        let task = tokio::spawn(async move {
            loop {
                sleep(LOCAL_RECHECK).await;
                if !(desk.serving)() || desk.host.is_draining() {
                    break;
                }
                match desk.verified().await {
                    Ok(Some(now)) if now == opened => {}
                    // A change in progress. Each effect checks again itself.
                    Err(HostError::Busy(_)) => {}
                    _ => break,
                }
            }
            ended.send_replace(false);
        });
        Self { flag, task }
    }

    fn check(&self, serving: &Serving) -> Serving {
        let (flag, serving) = (Arc::clone(&self.flag), Arc::clone(serving));
        Arc::new(move || *flag.borrow() && serving())
    }

    async fn ended(&self) {
        let _ = self.flag.subscribe().wait_for(|live| !*live).await;
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        self.flag.send_replace(false);
        self.task.abort();
    }
}

impl LocalDesk {
    async fn verified(&self) -> Result<Option<Verified>, HostError> {
        let access = self.mount.access.clone();
        tokio::task::spawn_blocking(move || access.verified())
            .await
            .map_err(|_| unavailable())?
    }

    async fn receive(self, stream: UnixStream) {
        let Some(uid) = own_peer(&stream) else {
            return;
        };
        let wire = Wire::new(stream);
        if let Err(code) = self.converse(&wire, uid).await {
            let _ = timeout(LOCAL_DELIVERY, wire.refuse(code)).await;
        }
    }

    /// Ends without an error when the client is gone or breaks the protocol.
    async fn converse(&self, wire: &Wire, uid: u32) -> Result<(), Refusal> {
        let first = timeout(LOCAL_FIRST_FRAME, wire.request()).await;
        let Ok(Ok(Some(LocalRequest::Open {
            version,
            profile,
            instance,
        }))) = first
        else {
            return Ok(());
        };
        let opened = self
            .verified()
            .await
            .map_err(|error| Refusal::from(&error))?
            .ok_or(Refusal::Off)?;
        if version != WIRE_VERSION {
            return Err(Refusal::Unavailable);
        }
        if opened.proof.uid != uid {
            return Err(Refusal::Changed);
        }
        if profile != self.mount.access.profile() {
            return Err(Refusal::WrongProfile);
        }
        if instance != opened.proof.instance.instance_id {
            return Err(Refusal::WrongInstance);
        }
        let instance = self
            .mount
            .instances
            .iter()
            .find(|mounted| mounted.key == opened.proof.instance)
            .cloned()
            .ok_or(Refusal::NotMounted)?;
        let alive = Alive::watch(self.clone(), opened);
        let live = alive.check(&self.serving);
        let gate = local_gate(self.mount.access.remote_dir(), Arc::clone(&live));
        let connection = self
            .host
            .connect_persistent_uia_local(uid, live, gate)
            .await
            .map_err(|error| Refusal::from(&error))?;
        if !matches!(timeout(LOCAL_DELIVERY, wire.opened()).await, Ok(Ok(()))) {
            return Ok(());
        }
        LocalVisit {
            desk: self,
            wire,
            alive: &alive,
            connection,
            instance,
            issued: 0,
            cursors: VecDeque::new(),
            proof: None,
        }
        .serve()
        .await
    }
}

/// Why one request got no regular reply.
enum Stop {
    /// Nothing was sent yet, so a fixed refusal can answer.
    Refused(Refusal),
    /// The connection cannot be used any more.
    Closed,
}

/// One admitted connection. Page positions and the proof for a message stay
/// here, the client only knows their numbers.
struct LocalVisit<'a> {
    desk: &'a LocalDesk,
    wire: &'a Wire,
    alive: &'a Alive,
    connection: Arc<HostConnection>,
    instance: AssistantInstanceRef,
    issued: u64,
    cursors: VecDeque<(u64, AssistantHistoryCursor)>,
    /// Of the newest page only, with its configuration.
    proof: Option<(u64, NonZeroU64, AssistantSubmitHorizon)>,
}

impl LocalVisit<'_> {
    async fn serve(mut self) -> Result<(), Refusal> {
        loop {
            let request = tokio::select! {
                biased;
                () = self.alive.ended() => return Err(self.refusal(false).await),
                request = self.wire.request() => request,
            };
            let Ok(Some(request)) = request else {
                return Ok(());
            };
            let answered = match request {
                LocalRequest::Open { .. } => return Ok(()),
                LocalRequest::Status {} => self.status().await,
                LocalRequest::History { before, limit } => self.history(before, limit).await,
                LocalRequest::Submit {
                    proof,
                    request_id,
                    text,
                } => self.submit(proof, request_id, text).await,
                LocalRequest::Receipt {
                    request_id,
                    config_revision,
                } => self.receipt(&request_id, config_revision).await,
            };
            match answered {
                Ok(()) => {}
                Err(Stop::Closed) => return Ok(()),
                Err(Stop::Refused(code)) => {
                    let sent = timeout(LOCAL_DELIVERY, self.wire.refuse(code)).await;
                    if !matches!(sent, Ok(Ok(()))) {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// The reason a client may know. An internal error never leaves the host.
    async fn refusal(&self, busy: bool) -> Refusal {
        match self.desk.verified().await {
            Ok(Some(_)) if busy => Refusal::Busy,
            Ok(Some(_)) => Refusal::Unavailable,
            Ok(None) => Refusal::Off,
            Err(error) => Refusal::from(&error),
        }
    }

    async fn refused(&self, error: PortError) -> Stop {
        Stop::Refused(self.refusal(matches!(error, PortError::Busy(_))).await)
    }

    fn number(&mut self) -> u64 {
        self.issued += 1;
        self.issued
    }

    async fn presentation(&self) -> Result<AssistantPresentationSnapshot, Stop> {
        match self
            .connection
            .read_persistent_uia_presentation(self.instance.key.instance_id.clone())
            .await
        {
            Ok(shown) => Ok(shown),
            Err(error) => Err(self.refused(error.into()).await),
        }
    }

    async fn page(
        &self,
        config_revision: NonZeroU64,
        before: Option<AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> Result<(harw_session_host::AssistantHistoryPage, AssistantDeliveryGuard), Stop> {
        let read = self
            .connection
            .persistent_uia_history_v2(AssistantHistoryV2Query {
                instance_id: self.instance.key.instance_id.clone(),
                config_revision,
                thread_id: None,
                before,
                limit,
            })
            .await;
        let guarded = read.and_then(|read| {
            let guard = self.connection.persistent_uia_delivery_guard(
                read.page.submit_horizon(),
                AssistantDeliveryScope::History,
            )?;
            Ok((read.page, guard))
        });
        match guarded {
            Ok(guarded) => Ok(guarded),
            Err(error) => Err(self.refused(error).await),
        }
    }

    async fn status(&self) -> Result<(), Stop> {
        let shown = self.presentation().await?;
        // The guard of a read holds the authority for the whole reply.
        let (_, guard) = self
            .page(shown.config_revision, None, NonZeroU16::MIN)
            .await?;
        let status = local_status(shown);
        self.release(&guard, &LocalReply::Status { status }).await
    }

    async fn history(&mut self, before: Option<u64>, limit: NonZeroU16) -> Result<(), Stop> {
        let cursor = match before {
            None => None,
            Some(number) => Some(
                self.cursors
                    .iter()
                    .find(|(issued, _)| *issued == number)
                    .map(|(_, cursor)| cursor.clone())
                    .ok_or(Stop::Refused(Refusal::Unavailable))?,
            ),
        };
        let shown = self.presentation().await?;
        let limit = NonZeroU16::new(LOCAL_PAGE).map_or(limit, |most| limit.min(most));
        let (page, guard) = self.page(shown.config_revision, cursor, limit).await?;
        if page.recorded_at().len() != page.messages.len() {
            return Err(Stop::Refused(Refusal::Unavailable));
        }
        let remote_dir = self.desk.mount.access.remote_dir().to_owned();
        let known = tokio::task::spawn_blocking(move || known_origins(&remote_dir))
            .await
            .unwrap_or_default();
        let times = page.recorded_at().to_vec();
        let horizon = page.submit_horizon();
        let rows = page.messages.into_iter().zip(times);
        let rows = rows
            .map(|(message, recorded_at)| LocalRow {
                origin: known
                    .contains(message.id.as_str())
                    .then_some(Origin::LocalDevice),
                id: message.id,
                role: match message.role {
                    AssistantHistoryRole::User => LocalRole::User,
                    AssistantHistoryRole::Assistant => LocalRole::Assistant,
                },
                text: message.text,
                truncated: message.truncated,
                recorded_at,
            })
            .collect();
        let older = page.next.map(|cursor| {
            let number = self.number();
            self.cursors.push_back((number, cursor));
            if self.cursors.len() > LOCAL_CURSORS {
                self.cursors.pop_front();
            }
            number
        });
        let proof = before.is_none().then(|| {
            let number = self.number();
            self.proof = Some((number, shown.config_revision, horizon));
            number
        });
        let reply = LocalReply::History {
            status: local_status(shown),
            rows,
            before: older,
            proof,
        };
        self.release(&guard, &reply).await
    }

    /// Sends at most once. The proof is used up before the call, and nothing
    /// here repeats it. A client which leaves cancels the turn, but its end is
    /// still awaited.
    async fn submit(&mut self, proof: u64, request_id: String, text: String) -> Result<(), Stop> {
        let unusable = || Stop::Refused(Refusal::Unavailable);
        let (_, config_revision, horizon) = self
            .proof
            .take()
            .filter(|(issued, ..)| *issued == proof)
            .ok_or_else(unusable)?;
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| unusable())?;
        let request = AssistantSubmitV2Request {
            instance_id: self.instance.key.instance_id.clone(),
            config_revision,
            proof: AssistantSubmitProof::from_opaque_digest(ContentDigest::of(&nonce)),
            request_id,
            text,
            purposes: Vec::new(),
            restriction: None,
            queue: AssistantQueueChoice::Queue,
            thread_id: None,
            attachments: Vec::new(),
        };
        request.validate().map_err(|_| unusable())?;
        let message = ItemId::try_from_str(request.request_id.as_str())
            .ok()
            .and_then(|client| {
                canonical_persistent_uia_user_message_id(
                    &self.instance.key,
                    self.connection.identity(),
                    &client,
                )
                .ok()
            })
            .ok_or_else(unusable)?;
        let remote_dir = self.desk.mount.access.remote_dir().to_owned();
        tokio::task::spawn_blocking(move || remember_origin(&remote_dir, &message))
            .await
            .map_err(|_| unusable())?
            .map_err(|_| unusable())?;

        let confirmation = horizon.clone();
        let cancel = CancelToken::new();
        let running =
            self.connection
                .persistent_uia_submit_v2(horizon, request.clone(), cancel.clone());
        tokio::pin!(running);
        let finished = tokio::select! {
            biased;
            outcome = &mut running => Some(outcome),
            () = self.wire.closed() => None,
            () = self.alive.ended() => None,
        };
        let outcome = match finished {
            Some(outcome) => outcome,
            None => {
                cancel.cancel(CancelReason::User);
                running.await
            }
        };
        // From here on every doubt is reported as uncertain, never as refused.
        let certain = outcome.ok().and_then(|outcome| {
            let outcome = valid_outcome(&request, outcome)?;
            let guard = self
                .connection
                .persistent_uia_delivery_guard(
                    confirmation,
                    AssistantDeliveryScope::TurnConfirmation,
                )
                .ok()?;
            Some((guard, LocalReply::Submitted { outcome }))
        });
        if let Some((guard, reply)) = certain {
            match self.release(&guard, &reply).await {
                Err(Stop::Refused(_)) => {}
                settled => return settled,
            }
        }
        match timeout(LOCAL_DELIVERY, self.wire.uncertain()).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Stop::Closed),
        }
    }

    async fn receipt(&self, request_id: &str, config_revision: NonZeroU64) -> Result<(), Stop> {
        let client =
            ItemId::try_from_str(request_id).map_err(|_| Stop::Refused(Refusal::Unavailable))?;
        let read = self
            .connection
            .read_persistent_uia_submit_status_guarded(
                &self.instance,
                config_revision,
                &client,
                None,
            )
            .await;
        let (status, guard) = match read {
            Ok(read) => read,
            Err(error) => return Err(self.refused(error.into()).await),
        };
        let reply = LocalReply::Receipt {
            status: match status {
                AssistantSubmitStatus::Unknown => LocalReceipt::Unknown,
                AssistantSubmitStatus::UserCommitted { .. } => LocalReceipt::Stored,
                AssistantSubmitStatus::Completed { .. } => LocalReceipt::Completed,
            },
            origin: Origin::LocalDevice,
        };
        self.release(&guard, &reply).await
    }

    /// Send one reply in single nonblocking writes. Every write runs under the
    /// complete authority, and no lock is held while the client is slow.
    async fn release(
        &self,
        guard: &AssistantDeliveryGuard,
        reply: &LocalReply,
    ) -> Result<(), Stop> {
        let frame = reply_frame(reply).map_err(|_| Stop::Refused(Refusal::Unavailable))?;
        let deadline = Instant::now() + LOCAL_DELIVERY;
        let stream = self.wire.stream();
        let mut sent = 0;
        while sent < frame.len() {
            if Instant::now() >= deadline {
                break;
            }
            let mut full = false;
            let step = guard.try_release(&mut || match stream.try_write(&frame[sent..]) {
                Ok(0) => Err(PortError::Revoked),
                Ok(count) => {
                    sent += count;
                    Ok(())
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    full = true;
                    Ok(())
                }
                Err(_) => Err(PortError::Revoked),
            });
            match step {
                Ok(Poll::Ready(())) if full => {
                    if !matches!(timeout_at(deadline, stream.writable()).await, Ok(Ok(()))) {
                        break;
                    }
                }
                Ok(Poll::Ready(())) => {}
                Ok(Poll::Pending) | Err(PortError::Busy(_)) => sleep(LOCAL_PAUSE).await,
                Err(error) if sent == 0 => return Err(self.refused(error).await),
                Err(_) => break,
            }
        }
        if sent == frame.len() {
            Ok(())
        } else {
            Err(Stop::Closed)
        }
    }
}

fn local_status(shown: AssistantPresentationSnapshot) -> LocalStatus {
    LocalStatus {
        display_name: shown.display_name,
        availability: shown.availability,
        config_revision: shown.config_revision,
        unread_count: shown.unread_count,
    }
}

/// The same check every remote reply passes.
fn valid_outcome(
    request: &AssistantSubmitV2Request,
    outcome: AssistantSubmitV2Outcome,
) -> Option<AssistantSubmitV2Outcome> {
    let reply = AssistantSubmitV2Reply {
        request_id: request.request_id.clone(),
        thread_id: None,
        outcome,
    };
    reply.validate_for(request).ok()?;
    Some(reply.outcome)
}

/// A direct client hosts no ordinary session, so this driver runs nothing.
struct NoOrdinaryTurns;

impl NoOrdinaryTurns {
    fn refused<T: Send + 'static>() -> DriverFuture<'static, T> {
        Box::pin(async {
            Err(HostError::Denied(
                "this host only serves the personal conversation".into(),
            ))
        })
    }
}

impl TurnDriver for NoOrdinaryTurns {
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Self::refused()
    }

    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Self::refused()
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Self::refused()
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Self::refused()
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

/// The conversation hosted by a direct client while no gateway runs. It is
/// served through the same handler as the socket of the gateway.
pub(crate) struct LocalConversation {
    desk: LocalDesk,
    epoch: NonZeroU64,
    visits: JoinSet<()>,
    follow: Option<RunningWatch>,
    stop: watch::Sender<bool>,
    /// Stands for the listener the profile watch expects.
    parked: JoinHandle<()>,
}

impl LocalConversation {
    /// Opening ends every earlier host of this directory. The leases prove
    /// that no gateway and no second client runs. The caller has also ruled
    /// out an older gateway, which knows no lease.
    pub(crate) fn open(
        target: &Target,
        _opening: &GatewayLease,
        _client: &ClientLease,
    ) -> Result<Self, HostError> {
        let remote_dir = target.remote_dir();
        let record = target.record();
        let registry =
            Arc::new(Registry::open(remote_dir.to_owned()).map_err(HostError::Storage)?);
        let host = Arc::new(SessionHost::open(
            HostConfig::new(remote_dir.join("host")),
            Arc::new(NoOrdinaryTurns),
            Arc::new(MemoryTranscripts::new()),
            Arc::new(MemoryApprovals::new()),
        )?);
        let epoch = NonZeroU64::new(host.epoch()).ok_or_else(unavailable)?;
        host.install_user_memberships(registry.clone())?;
        // The target compared this key with the one of the local node.
        let mounted = mount_with_key(
            &host,
            remote_dir,
            target.home(),
            &record.coordinator_node,
            record.coordinator_key,
            registry,
            None,
        )?;
        let Some(MountedServices {
            local: Some(mount),
            follow,
            ..
        }) = mounted
        else {
            return Err(HostError::NotFound);
        };
        let (stop, serving) = watch::channel(false);
        let parked = tokio::spawn(std::future::pending::<()>());
        let follow = follow
            .map(|follow| follow.start(Arc::clone(&host), stop.subscribe(), parked.abort_handle()));
        Ok(Self {
            desk: LocalDesk {
                host,
                mount,
                serving: Arc::new(move || serving.has_changed().is_ok() && !*serving.borrow()),
            },
            epoch,
            visits: JoinSet::new(),
            follow,
            stop,
            parked,
        })
    }

    /// The client end of a new private connection.
    pub(crate) fn dial(&mut self) -> io::Result<UnixStream> {
        let (client, served) = UnixStream::pair()?;
        self.visits.spawn(self.desk.clone().receive(served));
        Ok(client)
    }

    /// Resolves when another process took over the conversation. This host is
    /// drained then and never opens again by itself.
    pub(crate) async fn replaced(&self) {
        while self.desk.host.admits_owner_epoch(self.epoch) {
            sleep(LOCAL_EPOCH_CHECK).await;
        }
        self.desk.host.drain(0);
    }

    /// The caller has dropped its end, so a running turn is already cancelled.
    pub(crate) async fn close(mut self) {
        let finished = async { while self.visits.join_next().await.is_some() {} };
        if timeout(LOCAL_TURN_END, finished).await.is_err() {
            tracing::warn!("A local Personal UIA turn did not end in time");
        }
        self.desk.host.drain(0);
        self.stop.send_replace(true);
        if let Some(follow) = self.follow.take() {
            follow.stop_and_join().await;
        }
        self.visits.shutdown().await;
        self.parked.abort();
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
            // An unreadable file refuses the turn. It may hold a restriction.
            let defaults = submission.turn_defaults().await?;
            let purpose =
                live::selected_purpose(&request.text, &[], defaults.purpose).unwrap_or(purpose);
            let context = live::turn_context(&request.text, purpose, &[], defaults, None);
            let message = submission::Message {
                request_id: request.request_id,
                text: request.text,
                config_revision: request.config_revision,
                purpose,
                context,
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
            end.first_version(cancel.is_cancelled())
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
