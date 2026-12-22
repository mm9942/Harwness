//! Optional Hub-only composition for independently enrolled managed routes.

use std::{
    collections::BTreeSet,
    fs::{File, Metadata},
    io::Read,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_cloud_gateway::{
    owner_direct_link::ConfiguredOwnerDirectLink,
    owner_ingress::{HubIngressError, ManagedStatusEvidence, ManagedStatusSource},
    owner_process_proof::{DestinationProcessKeyPin, hub_observer::prove_hub_successor},
};
use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_node_transport::{LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::{OnionClient, OnionLocator};
use harw_protocol::onion_rollover::{RouteScope, hub_observer::HubObserverScope};
use harw_session_remote::{
    ConnectionProfile,
    rollover::{
        LocatorAuthority, LocatorGeneration, MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle,
        RolloverEnrollment, VerifiedHubClientHistory,
    },
};
use harw_types::NodeId;
use serde::Deserialize;

use super::{
    ConfiguredOnion, decode_hex,
    observer_floor::{HubObserverFloor, RECORD_LIMIT, SignedHubObserverCheckpoint},
    plain_absolute, private_directory,
};

const INVALID: &str = "Owner Hub: managed observer enrollment or retained route does not match";
const SOURCE_ERROR: &str = "Owner Hub: managed observer input is not a stable private file";
const PROOF_ERROR: &str =
    "Owner Hub: managed Owner did not prove the independently signed successor";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfiguredObserver {
    scope: HubObserverScope,
    client_scope: RouteScope,
    client_genesis_onion: String,
    client_authority_public_key_hex: String,
    client_recipient_public_key_hex: String,
    observer_public_key_hex: String,
    client_history_file: Option<PathBuf>,
    signed_checkpoint_file: PathBuf,
    runtime_directory: PathBuf,
    retention_directory: PathBuf,
    #[serde(default)]
    pub(super) provision_once: bool,
}

pub(super) struct LinkContext<'a> {
    pub(super) hub_locator: &'a OnionLocator,
    pub(super) local: &'a LocalNode,
    pub(super) tor: &'a OnionClient,
    pub(super) home: &'a Path,
    pub(super) onion: &'a ConfiguredOnion,
    pub(super) owner_directory: &'a Path,
    pub(super) observe_directory: &'a Path,
    pub(super) deadline: Instant,
}

pub(super) struct SelectedObserver {
    pub(super) link: ConfiguredOwnerDirectLink,
    pub(super) status: Arc<ObserverStatusSource>,
    pub(super) watched: Vec<Arc<WatchInput>>,
}

pub(super) struct ObserverStatusSource {
    floor: HubObserverFloor,
    history: VerifiedHubClientHistory,
    scope: HubObserverScope,
    client_scope: RouteScope,
    observer_key: Arc<[u8]>,
    watched: Vec<Arc<WatchInput>>,
}

impl ManagedStatusSource for ObserverStatusSource {
    fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
        let check_inputs = || self.watched.iter().all(|input| input.is_current());
        if !check_inputs() {
            return Err(HubIngressError::Forbidden);
        }
        let (signed, checkpoint_id) = self
            .floor
            .current_signed(&self.history)
            .map_err(|_| HubIngressError::Forbidden)?;
        if !check_inputs() {
            return Err(HubIngressError::Forbidden);
        }
        Ok(ManagedStatusEvidence {
            scope: self.scope.clone(),
            client_scope: self.client_scope.clone(),
            client_authority: self.scope.client_authority_key,
            checkpoint: signed.checkpoint,
            checkpoint_id,
            observer_key: Arc::clone(&self.observer_key),
            observer_signature: signed.signature,
        })
    }
}

enum FloorTransition {
    Keep(HubObserverFloor),
    Advance(HubObserverFloor, [u8; 32]),
    Provision,
}

impl ConfiguredObserver {
    pub(super) async fn select(
        &self,
        context: &LinkContext<'_>,
        identity: NodeIdentity,
        pin: &DestinationProcessKeyPin,
        destinations: &mut BTreeSet<String>,
    ) -> Result<SelectedObserver, String> {
        self.check_enrollment(context, &identity)?;
        let (history, mut watched) = self.read_client_history(&identity, context.hub_locator)?;
        let (bytes, watch) = WatchInput::read(&self.signed_checkpoint_file, RECORD_LIMIT)?;
        watched.push(watch);
        let candidate: SignedHubObserverCheckpoint =
            serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        let observer_key = decode_hex(&self.observer_public_key_hex).ok_or(INVALID)?;
        let candidate_id = candidate.verified_target(&self.scope, &observer_key, &history)?;
        let locator: OnionLocator = candidate
            .checkpoint
            .owner_route
            .locator
            .parse()
            .map_err(|_| INVALID)?;
        if !destinations.insert(locator.to_string()) {
            return Err(INVALID.into());
        }
        let candidate_link =
            ConfiguredOwnerDirectLink::new_onion(locator, identity.clone()).map_err(|_| INVALID)?;

        let transition = if self.provision_once {
            if candidate.checkpoint.prior.is_some() {
                return Err(INVALID.into());
            }
            FloorTransition::Provision
        } else {
            let open = |expected| {
                HubObserverFloor::open_existing(
                    &self.runtime_directory,
                    &self.retention_directory,
                    self.scope.clone(),
                    &observer_key,
                    expected,
                )
            };
            match open(candidate_id) {
                Ok(floor) => FloorTransition::Keep(floor),
                Err(_) => {
                    let before = candidate.checkpoint.prior.ok_or(INVALID)?;
                    FloorTransition::Advance(open(before)?, before)
                }
            }
        };
        let proof = prove_hub_successor(
            context.tor,
            context.local,
            pin,
            &candidate_link,
            &self.scope,
            &candidate.checkpoint,
            context.deadline,
        )
        .await
        .map_err(|error| format!("{PROOF_ERROR} ({error})"))?;
        if watched.iter().any(|input| !input.is_current()) {
            return Err(SOURCE_ERROR.into());
        }
        let floor = match transition {
            FloorTransition::Keep(floor) => floor,
            FloorTransition::Advance(floor, before) => {
                floor.compare_and_set(before, &candidate, &history, &proof)?;
                floor
            }
            FloorTransition::Provision => HubObserverFloor::provision(
                &self.runtime_directory,
                &self.retention_directory,
                self.scope.clone(),
                &observer_key,
                &candidate,
                &history,
                &proof,
            )?,
        };
        let current = floor.current(&history)?;
        proof
            .authorizes(&self.scope, &current)
            .map_err(|error| format!("{PROOF_ERROR} after floor selection ({error})"))?;
        if watched.iter().any(|input| !input.is_current()) {
            return Err(SOURCE_ERROR.into());
        }
        let locator: OnionLocator = current.owner_route.locator.parse().map_err(|_| INVALID)?;
        let link = ConfiguredOwnerDirectLink::new_onion(locator, identity).map_err(|_| INVALID)?;
        let watched: Vec<_> = watched.into_iter().map(Arc::new).collect();
        let status = Arc::new(ObserverStatusSource {
            floor,
            history,
            scope: self.scope.clone(),
            client_scope: self.client_scope.clone(),
            observer_key: observer_key.into(),
            watched: watched.clone(),
        });
        Ok(SelectedObserver {
            link,
            status,
            watched,
        })
    }

    fn check_enrollment(
        &self,
        context: &LinkContext<'_>,
        identity: &NodeIdentity,
    ) -> Result<(), String> {
        if self.scope.owner_node != identity.node_id.as_str()
            || node_key_fingerprint(&identity.public_key) != Some(self.scope.owner_transport_key)
            || self.scope.hub_node != context.local.node_id().as_str()
            || node_key_fingerprint(&context.local.identity.public_key)
                != Some(self.scope.hub_transport_key)
            || self.scope.hub_onion != context.hub_locator.to_string()
        {
            return Err(INVALID.into());
        }

        let protected = [
            context.home,
            context.owner_directory,
            context.observe_directory,
            &context.onion.service_state,
            &context.onion.service_cache,
            &context.onion.outbound_state,
            &context.onion.outbound_cache,
            &self.runtime_directory,
        ];
        let retention = &self.retention_directory;
        if !plain_absolute(retention)
            || !plain_absolute(&self.runtime_directory)
            || self.signed_checkpoint_file.starts_with(retention)
            || self
                .client_history_file
                .as_deref()
                .is_some_and(|path| path.starts_with(retention))
        {
            return Err(INVALID.into());
        }
        let retained = private_directory(retention)
            .ok_or(INVALID)?
            .metadata()
            .map_err(|_| INVALID)?;
        for path in protected {
            let other = std::fs::metadata(path).map_err(|_| INVALID)?;
            if retention.starts_with(path)
                || path.starts_with(retention)
                || (retained.dev(), retained.ino()) == (other.dev(), other.ino())
            {
                return Err(INVALID.into());
            }
        }
        Ok(())
    }

    fn read_client_history(
        &self,
        identity: &NodeIdentity,
        hub_locator: &OnionLocator,
    ) -> Result<(VerifiedHubClientHistory, Vec<WatchInput>), String> {
        let client_key = decode_hex(&self.client_authority_public_key_hex).ok_or(INVALID)?;
        let client_fingerprint = harw_protocol::onion_rollover::digest(&client_key);
        self.scope
            .matches_client(&self.client_scope, client_fingerprint)
            .map_err(|_| INVALID)?;
        let authority = LocatorAuthority::from_trusted_key(
            self.client_scope.authority_id.clone(),
            self.client_scope.authority_version,
            client_key,
        )
        .map_err(|_| INVALID)?;
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": "Owner Hub managed Client",
                "server_node_id": identity.node_id.as_str(),
                "server_public_key_hex": data_encoding::HEXLOWER.encode(&identity.public_key),
                "onion": &self.client_genesis_onion,
            })
            .to_string(),
        )
        .map_err(|_| INVALID)?;
        let genesis = profile.onion().ok_or(INVALID)?;
        if genesis.host() == hub_locator.host() || genesis.to_string() != self.client_genesis_onion
        {
            return Err(INVALID.into());
        }
        // Public Client recipient enrollment is needed only for read-only
        // replay. The Hub keeps its separately pinned authenticated identity.
        let recipient = NodeIdentity {
            node_id: NodeId::try_from_str(&self.client_scope.recipient_node)
                .map_err(|_| INVALID)?,
            public_key: decode_hex(&self.client_recipient_public_key_hex).ok_or(INVALID)?,
            key_ref: String::new(),
        };
        let enrollment = RolloverEnrollment::from_trusted_profile(
            self.client_scope.clone(),
            &profile,
            &recipient,
            authority,
            LocatorGeneration::FIRST,
        )
        .map_err(|_| INVALID)?;
        let mut watched = Vec::new();
        let bundle = if let Some(path) = self.client_history_file.as_deref() {
            let (bytes, watch) = WatchInput::read(path, MAX_RECOVERY_BUNDLE_BYTES as u64)?;
            watched.push(watch);
            Some(RecoveryBundle::from_json(&bytes).map_err(|_| INVALID)?)
        } else {
            None
        };
        let history = enrollment
            .verify_hub_observer_history(bundle.as_ref())
            .map_err(|_| INVALID)?;
        Ok((history, watched))
    }
}

/// Keep only the identity of public signed inputs. Replacing or modifying an
/// input after startup stops this Hub incarnation and its prepared connections.
pub(super) struct WatchInput {
    path: PathBuf,
    stamp: FileStamp,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    len: u64,
    ctime: i64,
    ctime_ns: i64,
}

impl From<Metadata> for FileStamp {
    fn from(value: Metadata) -> Self {
        Self {
            device: value.dev(),
            inode: value.ino(),
            len: value.len(),
            ctime: value.ctime(),
            ctime_ns: value.ctime_nsec(),
        }
    }
}

impl WatchInput {
    fn read(path: &Path, limit: u64) -> Result<(Vec<u8>, Self), &'static str> {
        let (parent, file, stamp) = open_input(path)?;
        if stamp.len > limit {
            return Err(SOURCE_ERROR);
        }
        let mut bytes = Vec::new();
        (&file)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| SOURCE_ERROR)?;
        if bytes.len() as u64 != stamp.len
            || FileStamp::from(file.metadata().map_err(|_| SOURCE_ERROR)?) != stamp
            || !same_file_at(
                parent.as_fd(),
                Path::new(path.file_name().ok_or(SOURCE_ERROR)?),
                &file,
            )
            .map_err(|_| SOURCE_ERROR)?
        {
            return Err(SOURCE_ERROR);
        }
        Ok((
            bytes,
            Self {
                path: path.into(),
                stamp,
            },
        ))
    }

    fn is_current(&self) -> bool {
        open_input(&self.path).is_ok_and(|(_, _, stamp)| stamp == self.stamp)
    }
}

fn open_input(path: &Path) -> Result<(File, File, FileStamp), &'static str> {
    if !plain_absolute(path) {
        return Err(SOURCE_ERROR);
    }
    let parent = private_directory(path.parent().ok_or(SOURCE_ERROR)?).ok_or(SOURCE_ERROR)?;
    let name = Path::new(path.file_name().ok_or(SOURCE_ERROR)?);
    let file =
        open_beneath(parent.as_fd(), name, OpenMode::read_only()).map_err(|_| SOURCE_ERROR)?;
    ensure_private_regular(&file).map_err(|_| SOURCE_ERROR)?;
    let metadata = file.metadata().map_err(|_| SOURCE_ERROR)?;
    if metadata.nlink() != 1 {
        return Err(SOURCE_ERROR);
    }
    Ok((parent, file, FileStamp::from(metadata)))
}

pub(super) async fn wait_for_change(inputs: Vec<Arc<WatchInput>>) {
    if inputs.is_empty() {
        std::future::pending::<()>().await;
    }
    let inputs: Arc<[Arc<WatchInput>]> = inputs.into();
    loop {
        let snapshot = Arc::clone(&inputs);
        if !matches!(
            tokio::task::spawn_blocking(move || snapshot.iter().all(|input| input.is_current()))
                .await,
            Ok(true)
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn managed_observer_input_snapshot_detects_replacement_and_removal() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = temp.path().join("observer.json");
        let replacement = temp.path().join("next.json");
        let write_private = |path: &Path| -> TestResult {
            fs::write(path, b"{}").map_err(ctx("fixture file"))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(ctx("fixture mode"))
        };
        write_private(&path)?;
        let (_, watch) = WatchInput::read(&path, 8).map_err(ctx("capture observer input"))?;
        assert!(watch.is_current());
        write_private(&replacement)?;
        fs::rename(&replacement, &path).map_err(ctx("replace observer input"))?;
        assert!(!watch.is_current());
        let (_, watch) = WatchInput::read(&path, 8).map_err(ctx("capture replacement"))?;
        fs::remove_file(&path).map_err(ctx("remove observer input"))?;
        assert!(!watch.is_current());
        Ok(())
    }

    #[test]
    fn managed_observer_input_snapshot_rejects_oversize_and_symlink() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = temp.path().join("observer.json");
        let symlink = temp.path().join("alias.json");
        fs::write(&path, b"{}").map_err(ctx("fixture file"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("fixture mode"))?;
        std::os::unix::fs::symlink(&path, &symlink).map_err(ctx("create alias"))?;
        assert!(WatchInput::read(&path, 1).is_err());
        assert!(WatchInput::read(&symlink, 8).is_err());
        Ok(())
    }
}
