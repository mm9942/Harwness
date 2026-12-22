//! Private state of this role's signed address changes: the separate address
//! key, its pin journal and floor, and one Onion identity per generation.
//! The paired genesis service keeps its place and stays the Hub's identity.

use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::File,
    os::fd::AsFd,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
use harw_cloud_gateway::fleet::PeerBinding;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, entry_type_at, write_atomic_at_with_outcome,
};
use harw_node_transport::NodeIdentity;
use harw_onion::{OnionLocator, rotation::LocatorGeneration};
use harw_protocol::onion_rollover::{RouteScope, fleet_hub_authority_id, fleet_hub_scope};
use harw_session_remote::rollover::{
    CheckpointOwner, HubAddressController, LocatorAuthority, PinCheckpoint, PinMount,
    RolloverEnrollment, RolloverError,
};
use harw_types::NodeId;

use super::local_identity::{self, GENESIS, ROLE};
use crate::{
    MobileFleetHubCandidate, MobileFleetHubCustody, MobileFleetHubKeyPin,
    MobileFleetLocalIdentityError as IdentityError,
};

const KEY_VERSION: u32 = 1;
const DIRECTORY: &str = "address";
const KEY: &str = "key-v1.pk8";
const KEY_RESERVATION: &str = "key-reservation-v1.json";
const PINS: &str = "pins";
const FLOOR_DIRECTORY: &str = "address-floor";
const FLOOR: &str = "floor-v1";
const GENESIS_RETIRED: &str = "genesis-retired-v1";
const RETIRED: &str = "retired-v1";
const MAX_KEY: u64 = 16 * 1024;

/// A peer that is offline for longer catches up after a later commit only.
pub(super) const OFFER_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

type Result<T> = std::result::Result<T, RolloverError>;

/// The public half, entered once in the Fleet configuration of every peer.
#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubAddressKey {
    pub authority_id: String,
    pub version: u32,
    pub public_key_hex: String,
}

#[uniffi::export]
impl MobileFleetHubCustody {
    /// A local user action while no Hub role runs. It creates the separate key
    /// that signs address changes of this Hub, and nothing is published.
    /// Android supplies Context.noBackupFilesDir, never an externally chosen path.
    pub fn prepare_fleet_hub_address_key(
        &self,
        no_backup: String,
    ) -> std::result::Result<MobileFleetHubAddressKey, IdentityError> {
        let _idle = super::owner::role_slot().map_err(|_| IdentityError::Unavailable)?;
        // The paired identity must exist first. Its address is the genesis.
        let keys = local_identity::current_keys(self.key_state()?)?;
        let root = Path::new(&no_backup);
        local_identity::resolve_service(root, GENESIS, None, &keys.pin, false)?;
        stored_key(root, &keys.pin, true)?
            .map(|key| public_key(&key))
            .ok_or(IdentityError::Unavailable)
    }
}

/// The public key, or `None` while the user has not set one up.
pub(super) fn current_key(
    no_backup: &Path,
    pin: &MobileFleetHubKeyPin,
) -> std::result::Result<Option<MobileFleetHubAddressKey>, IdentityError> {
    Ok(stored_key(no_backup, pin, false)?.map(|key| public_key(&key)))
}

fn public_key(key: &PqdsaKeyPair) -> MobileFleetHubAddressKey {
    let public = key.public_key().as_ref();
    MobileFleetHubAddressKey {
        authority_id: fleet_hub_authority_id(public),
        version: KEY_VERSION,
        public_key_hex: hex::encode(public),
    }
}

/// A reserved key that is missing or unreadable is never generated again.
fn stored_key(
    no_backup: &Path,
    pin: &MobileFleetHubKeyPin,
    prepare: bool,
) -> std::result::Result<Option<PqdsaKeyPair>, IdentityError> {
    let absent = |error: IdentityError| match error {
        IdentityError::Unprepared => Ok(None),
        error => Err(error),
    };
    let role = local_identity::role_directory(no_backup, false)?;
    let directory = match local_identity::role_child(&role, DIRECTORY, prepare) {
        Ok(directory) => directory,
        Err(error) => return absent(error),
    };
    let _lock = match local_identity::locked_role(&directory, prepare) {
        Ok(lock) => lock,
        Err(error) => return absent(error),
    };
    let reserved: Option<MobileFleetHubKeyPin> =
        local_identity::read(&directory, KEY_RESERVATION)?;
    let stored = local_identity::read_bytes(&directory, KEY, MAX_KEY)?;
    match (reserved, stored) {
        (Some(reserved), _) if &reserved != pin => Err(IdentityError::Invalid),
        (Some(_), Some(bytes)) => PqdsaKeyPair::from_pkcs8(&ML_DSA_87_SIGNING, &bytes)
            .map(Some)
            .map_err(|_| IdentityError::Invalid),
        (None, None) if prepare => {
            let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)
                .map_err(|_| IdentityError::Unavailable)?;
            // AWS-LC's PKCS#8 document zeroizes its own allocation on drop.
            let document = key.to_pkcs8v1().map_err(|_| IdentityError::Unavailable)?;
            local_identity::write_new(&directory, KEY_RESERVATION, pin)?;
            local_identity::write_new_bytes(&directory, KEY, document.as_ref())?;
            Ok(Some(key))
        }
        (None, None) => Ok(None),
        _ => Err(IdentityError::Unavailable),
    }
}

/// The rollback floor beside the journal, never inside it.
struct Floor {
    scope: RouteScope,
    directory: File,
    write: Mutex<()>,
}

impl CheckpointOwner for Floor {
    fn current(&self, scope: &RouteScope) -> Result<Option<PinCheckpoint>> {
        if scope != &self.scope {
            return Err(RolloverError::Scope);
        }
        let Some(bytes) = local_identity::read_bytes(&self.directory, FLOOR, 64)
            .map_err(|_| RolloverError::Checkpoint)?
        else {
            return Ok(None);
        };
        // A rename that lost its sync result becomes durable before this floor
        // admits anything.
        self.directory
            .sync_all()
            .map_err(|_| RolloverError::Checkpoint)?;
        let bytes =
            <[u8; 64]>::try_from(bytes.as_slice()).map_err(|_| RolloverError::Checkpoint)?;
        Ok(Some(PinCheckpoint::from_retained_bytes(bytes)))
    }

    fn compare_and_set(
        &self,
        scope: &RouteScope,
        expected: Option<PinCheckpoint>,
        next: PinCheckpoint,
    ) -> Result<()> {
        let _write = self.write.lock().map_err(|_| RolloverError::Checkpoint)?;
        if self.current(scope)? != expected {
            return Err(RolloverError::Checkpoint);
        }
        match write_atomic_at_with_outcome(
            self.directory.as_fd(),
            OsStr::new(FLOOR),
            &next.retained_bytes(),
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            _ => Err(RolloverError::Checkpoint),
        }
    }
}

/// One generation of this service with its own retained Onion identity.
#[derive(Clone)]
pub(super) struct Route {
    pub(super) generation: LocatorGeneration,
    pub(super) locator: OnionLocator,
    pub(super) directory: PathBuf,
}

/// The signed address chain and the identities it names. The controller is the
/// only record of which address is active, pending or draining.
pub(super) struct Address {
    no_backup: PathBuf,
    pin: MobileFleetHubKeyPin,
    port: u16,
    pub(super) controller: HubAddressController,
    retired: Mutex<BTreeSet<LocatorGeneration>>,
}

impl Address {
    /// Open the chain of a Hub with an address key. Without a key the role
    /// keeps its one paired address and has no such state.
    pub(super) fn open(
        no_backup: &Path,
        current: &MobileFleetHubCandidate,
        fleet: &str,
        local: &PeerBinding,
    ) -> Result<Option<Self>> {
        let pin = &current.keys.pin;
        let Some(key) =
            stored_key(no_backup, pin, false).map_err(|_| RolloverError::Storage)?
        else {
            return Ok(None);
        };
        let genesis: OnionLocator = local.onion.parse().map_err(|_| RolloverError::Scope)?;
        let hub = NodeIdentity {
            node_id: NodeId::try_from_str(&local.node).map_err(|_| RolloverError::Scope)?,
            public_key: hex::decode(&current.keys.transport_public_key_hex)
                .map_err(|_| RolloverError::Scope)?,
            key_ref: String::new(),
        };
        let public = key.public_key().as_ref().to_vec();
        let id = fleet_hub_authority_id(&public);
        let scope = fleet_hub_scope(fleet, &local.node, local.fingerprint, &id, KEY_VERSION)?;
        let enrollment = RolloverEnrollment::for_fleet_hub(
            scope.clone(),
            &hub,
            &genesis,
            LocatorAuthority::from_trusted_key(id, KEY_VERSION, public)?,
        )?;

        let storage = |_| RolloverError::Storage;
        let role = local_identity::role_directory(no_backup, false).map_err(storage)?;
        let directory =
            local_identity::role_child(&role, DIRECTORY, false).map_err(storage)?;
        let _lock = local_identity::locked_role(&directory, false).map_err(storage)?;
        let floor = Floor {
            scope: scope.clone(),
            directory: local_identity::role_child(&role, FLOOR_DIRECTORY, true)
                .map_err(storage)?,
            write: Mutex::new(()),
        };
        let exists = |parent: &File, name: &str| {
            entry_type_at(parent.as_fd(), Path::new(name))
                .map(|found| found.is_some())
                .map_err(|_| RolloverError::Storage)
        };
        let retained = floor.current(&scope)?.is_some();
        let mode = match (retained, exists(&directory, PINS)?) {
            (true, true) => PinMount::ReconcileExisting,
            // The first later identity is created before anything is offered.
            // Without one, the paired address is still the whole chain.
            (false, false) if !exists(&role, &service_name(second()?))? => {
                PinMount::ProvisionIfAbsent
            }
            // A lost journal or floor is never replaced by a fresh one.
            _ => return Err(RolloverError::Storage),
        };
        let controller = HubAddressController::mount(
            &no_backup.join(ROLE).join(DIRECTORY).join(PINS),
            enrollment,
            key,
            Arc::new(floor),
            mode,
        )?;
        let address = Self {
            no_backup: no_backup.to_owned(),
            pin: pin.clone(),
            port: genesis.port(),
            controller,
            retired: Mutex::new(BTreeSet::new()),
        };
        // Learn an earlier marker before anything is served.
        address.replaced()?;
        Ok(Some(address))
    }

    pub(super) fn active_route(&self) -> Result<Route> {
        let (generation, locator) = self.controller.active()?;
        self.route(generation, locator)
    }

    /// The retained identity behind one address of the chain. A generation
    /// marked as retired is refused for good, also when the clock runs back.
    pub(super) fn route(
        &self,
        generation: LocatorGeneration,
        locator: OnionLocator,
    ) -> Result<Route> {
        if self.is_retired(generation)? {
            return Err(RolloverError::Stale);
        }
        let name = service_name(generation);
        let stored = local_identity::resolve_service(
            &self.no_backup,
            &name,
            Some(self.port),
            &self.pin,
            false,
        )
        .map_err(|_| RolloverError::Storage)?;
        if stored != locator.to_string() {
            return Err(RolloverError::Scope);
        }
        Ok(Route {
            generation,
            locator,
            directory: self.no_backup.join(ROLE).join(name),
        })
    }

    /// The address replaced by the last change with the end of its drain, until
    /// it is marked as retired. The clock does not hide it.
    pub(super) fn replaced(&self) -> Result<Option<(LocatorGeneration, OnionLocator, u64)>> {
        let Some(prior) = self.controller.draining(0)? else {
            return Ok(None);
        };
        Ok((!self.is_retired(prior.0)?).then_some(prior))
    }

    /// Create the next Onion identity and sign one offer for it. A retry after
    /// an interruption continues with the same identity and the same offer.
    pub(super) fn prepare(&self) -> Result<()> {
        let snapshot = self.controller.snapshot()?;
        if let Some(pending) = snapshot.pending() {
            // An expired offer is closed by the user, never replaced here.
            return if now_ms().is_some_and(|now| pending.offer.is_live(now)) {
                Ok(())
            } else {
                Err(RolloverError::Expired)
            };
        }
        // At most two addresses of this service run at the same time.
        if self.replaced()?.is_some() {
            return Err(RolloverError::Conflict);
        }
        let generation = snapshot
            .high_water()
            .next()
            .map_err(|_| RolloverError::Capacity)?;
        let locator: OnionLocator = local_identity::resolve_service(
            &self.no_backup,
            &service_name(generation),
            Some(self.port),
            &self.pin,
            true,
        )
        .map_err(|_| RolloverError::Storage)?
        .parse()
        .map_err(|_| RolloverError::Invalid)?;
        self.controller.reserve(&locator, OFFER_LIFETIME)?;
        Ok(())
    }

    /// Close one replaced or aborted generation durably. Call this before its
    /// publication is stopped.
    pub(super) fn retire(&self, generation: LocatorGeneration) -> Result<()> {
        if self.is_retired(generation)? {
            return Ok(());
        }
        if self.controller.active()?.0 == generation {
            return Err(RolloverError::Conflict);
        }
        let (directory, name) = self.marker(generation)?;
        local_identity::write_new(&directory, name, &generation.get())
            .map_err(|_| RolloverError::Storage)?;
        self.closed(generation)
    }

    pub(super) fn is_retired(&self, generation: LocatorGeneration) -> Result<bool> {
        let known = self
            .retired
            .lock()
            .map_err(|_| RolloverError::Storage)?
            .contains(&generation);
        if known {
            return Ok(true);
        }
        let (directory, name) = self.marker(generation)?;
        // Any marker closes the generation, also one that was cut short.
        let marked = entry_type_at(directory.as_fd(), Path::new(name))
            .map_err(|_| RolloverError::Storage)?
            .is_some();
        if marked {
            self.closed(generation)?;
        }
        Ok(marked)
    }

    fn closed(&self, generation: LocatorGeneration) -> Result<()> {
        self.retired
            .lock()
            .map_err(|_| RolloverError::Storage)?
            .insert(generation);
        Ok(())
    }

    fn marker(&self, generation: LocatorGeneration) -> Result<(File, &'static str)> {
        let (name, marker) = if generation == LocatorGeneration::FIRST {
            (DIRECTORY.to_owned(), GENESIS_RETIRED)
        } else {
            (service_name(generation), RETIRED)
        };
        let directory = local_identity::role_directory(&self.no_backup, false)
            .and_then(|role| local_identity::role_child(&role, &name, false))
            .map_err(|_| RolloverError::Storage)?;
        Ok((directory, marker))
    }

    /// Whether this publication may serve ordinary Fleet work: the active
    /// address, and the replaced one until its drain ends. A candidate answers
    /// only its own reachability probe.
    pub(super) fn serves(&self, generation: LocatorGeneration, locator: &OnionLocator) -> bool {
        let matches = |found: &(LocatorGeneration, OnionLocator)| {
            found.0 == generation && &found.1 == locator
        };
        if self
            .controller
            .active()
            .is_ok_and(|active| matches(&active))
        {
            return true;
        }
        let closed = self
            .retired
            .lock()
            .map_or(true, |retired| retired.contains(&generation));
        !closed
            && now_ms()
                .and_then(|now| self.controller.draining(now).ok().flatten())
                .is_some_and(|(prior, address, _)| matches(&(prior, address)))
    }
}

fn second() -> Result<LocatorGeneration> {
    LocatorGeneration::FIRST
        .next()
        .map_err(|_| RolloverError::Capacity)
}

fn service_name(generation: LocatorGeneration) -> String {
    if generation == LocatorGeneration::FIRST {
        GENESIS.to_owned()
    } else {
        format!("onion-g{}", generation.get())
    }
}

pub(super) fn now_ms() -> Option<u64> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

#[cfg(test)]
pub(super) mod tests;
