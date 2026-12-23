//! Optional Hub-only composition for independently enrolled managed routes.

use std::{
    collections::BTreeSet,
    fs::{File, Metadata},
    io::{ErrorKind, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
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
use tokio::sync::oneshot;

use super::{
    ConfiguredOnion, Refusal, decode_hex,
    genesis::{GenesisObserverSource, SignedHubGenesisProof},
    observer_floor::{
        HubObserverFloor, RECORD_LIMIT, SignedHubObserverCheckpoint, close_genesis,
        require_genesis_open,
    },
    plain_absolute, private_directory,
};

const INVALID: &str = "Owner Hub: managed observer enrollment or retained route does not match";
const SOURCE_ERROR: &str = "Owner Hub: managed observer input is not a stable private file";
const PROOF_ERROR: &str =
    "Owner Hub: managed Owner did not prove the independently signed successor";

// Reason classes for the log. They name the refused step, never its inputs.
const INPUT: &str = "input";
const ENROLLMENT: &str = "enrollment";
const CLIENT_HISTORY: &str = "client_history";
const CHECKPOINT: &str = "checkpoint";
const OWNER_PROOF: &str = "owner_proof";
const RETAINED_FLOOR: &str = "retained_floor";
const GENESIS_PROOF: &str = "genesis_proof";

fn refusal(class: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        class,
        message: message.into(),
    }
}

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
    /// Operator opt-in for a first-generation route without a signed Commit.
    #[serde(default)]
    genesis_proof_file: Option<PathBuf>,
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
    pub(super) status: Arc<dyn ManagedStatusSource>,
    pub(super) watched: Vec<Arc<WatchInput>>,
    /// Resolves after the last reader released the retained floor or the
    /// genesis evidence.
    pub(super) lease: Option<oneshot::Receiver<()>>,
}

pub(super) struct ObserverStatusSource {
    floor: HubObserverFloor,
    history: VerifiedHubClientHistory,
    scope: HubObserverScope,
    client_scope: RouteScope,
    observer_key: Arc<[u8]>,
    watched: Vec<Arc<WatchInput>>,
    // Fields drop in order. Keep this last, so its receiver resolves only
    // after the floor lock is gone.
    _lease: oneshot::Sender<()>,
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
    ) -> Result<SelectedObserver, Refusal> {
        self.check_enrollment(context, &identity)
            .map_err(|message| refusal(ENROLLMENT, message))?;
        let (history, mut watched) = self.read_client_history(&identity, context.hub_locator)?;
        if let Some(path) = self.genesis_proof_file.as_deref() {
            let Some(record) = history.first_commit() else {
                return self.select_genesis(path, identity, history, watched, destinations);
            };
            // End the genesis lane durably before acting on the Commit.
            close_genesis(&self.retention_directory, &self.scope, record)
                .map_err(|message| refusal(GENESIS_PROOF, message))?;
        }
        let (bytes, watch) = WatchInput::read(&self.signed_checkpoint_file, RECORD_LIMIT)
            .map_err(|message| refusal(INPUT, message))?;
        watched.push(watch);
        let invalid = || refusal(CHECKPOINT, INVALID);
        let candidate: SignedHubObserverCheckpoint =
            serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let observer_key = decode_hex(&self.observer_public_key_hex).ok_or_else(invalid)?;
        let candidate_id = candidate
            .verified_target(&self.scope, &observer_key, &history)
            .map_err(|message| refusal(CHECKPOINT, message))?;
        let locator: OnionLocator = candidate
            .checkpoint
            .owner_route
            .locator
            .parse()
            .map_err(|_| invalid())?;
        if !destinations.insert(locator.to_string()) {
            return Err(invalid());
        }
        let candidate_link = ConfiguredOwnerDirectLink::new_onion(locator, identity.clone())
            .map_err(|_| invalid())?;

        let floor_refused = |message: &'static str| refusal(RETAINED_FLOOR, message);
        let transition = if self.provision_once {
            if candidate.checkpoint.prior.is_some() {
                return Err(floor_refused(INVALID));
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
                    let before = candidate
                        .checkpoint
                        .prior
                        .ok_or_else(|| floor_refused(INVALID))?;
                    FloorTransition::Advance(open(before).map_err(floor_refused)?, before)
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
        .map_err(|error| refusal(OWNER_PROOF, format!("{PROOF_ERROR} ({error})")))?;
        require_current(&watched)?;
        let floor = match transition {
            FloorTransition::Keep(floor) => floor,
            FloorTransition::Advance(floor, before) => {
                floor
                    .compare_and_set(before, &candidate, &history, &proof)
                    .map_err(floor_refused)?;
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
            )
            .map_err(floor_refused)?,
        };
        let current = floor.current(&history).map_err(floor_refused)?;
        proof.authorizes(&self.scope, &current).map_err(|error| {
            refusal(
                OWNER_PROOF,
                format!("{PROOF_ERROR} after floor selection ({error})"),
            )
        })?;
        require_current(&watched)?;
        let locator: OnionLocator = current.owner_route.locator.parse().map_err(|_| invalid())?;
        let link =
            ConfiguredOwnerDirectLink::new_onion(locator, identity).map_err(|_| invalid())?;
        let watched: Vec<_> = watched.into_iter().map(Arc::new).collect();
        let (lease, released) = oneshot::channel();
        let status = Arc::new(ObserverStatusSource {
            floor,
            history,
            scope: self.scope.clone(),
            client_scope: self.client_scope.clone(),
            observer_key: observer_key.into(),
            watched: watched.clone(),
            _lease: lease,
        });
        Ok(SelectedObserver {
            link,
            status,
            watched,
            lease: Some(released),
        })
    }

    /// Admit the exact enrolled genesis route so the Hub can run before the
    /// first Commit and react to it. This opens no floor and dials no Owner.
    /// Its source serves only the separate genesis status lane, and only
    /// while every input and the missing Commit stay as admitted here.
    fn select_genesis(
        &self,
        path: &Path,
        identity: NodeIdentity,
        history: VerifiedHubClientHistory,
        mut watched: Vec<WatchInput>,
        destinations: &mut BTreeSet<String>,
    ) -> Result<SelectedObserver, Refusal> {
        let refused = |message: &'static str| refusal(GENESIS_PROOF, message);
        if self.provision_once {
            return Err(refused(INVALID));
        }
        require_genesis_open(&self.retention_directory).map_err(refused)?;
        let (bytes, watch) =
            WatchInput::read(path, RECORD_LIMIT).map_err(|message| refusal(INPUT, message))?;
        watched.push(watch);
        let signed: SignedHubGenesisProof =
            serde_json::from_slice(&bytes).map_err(|_| refused(INVALID))?;
        let observer_key =
            decode_hex(&self.observer_public_key_hex).ok_or_else(|| refused(INVALID))?;
        let locator = signed
            .verify(&self.scope, &observer_key, &history)
            .map_err(refused)?;
        let proof_id = signed
            .proof
            .commitment(&self.scope)
            .map_err(|_| refused(INVALID))?;
        if !destinations.insert(locator.to_string()) {
            return Err(refused(INVALID));
        }
        let link = ConfiguredOwnerDirectLink::new_onion(locator, identity)
            .map_err(|_| refused(INVALID))?;
        require_current(&watched)?;
        tracing::info!(
            "Owner Hub admitted a genesis route; its status lane ends with the first signed Commit"
        );
        let watched: Vec<_> = watched.into_iter().map(Arc::new).collect();
        let (lease, released) = oneshot::channel();
        let status = Arc::new(GenesisObserverSource {
            signed,
            proof_id,
            scope: self.scope.clone(),
            client_scope: self.client_scope.clone(),
            observer_key: observer_key.into(),
            history,
            retention: self.retention_directory.clone(),
            watched: watched.clone(),
            closed: AtomicBool::new(false),
            _lease: lease,
        });
        Ok(SelectedObserver {
            link,
            status,
            watched,
            // A renewal waits for the last genesis reader before the next
            // admission can close the lane and act on the Commit.
            lease: Some(released),
        })
    }

    /// Every configured signed input whose replacement can change admission.
    pub(super) fn input_paths(&self) -> impl Iterator<Item = &Path> {
        [
            self.client_history_file.as_deref(),
            Some(self.signed_checkpoint_file.as_path()),
            self.genesis_proof_file.as_deref(),
        ]
        .into_iter()
        .flatten()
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
            || self.input_paths().any(|path| path.starts_with(retention))
            // Without a history the first Commit could never close genesis.
            || (self.genesis_proof_file.is_some() && self.client_history_file.is_none())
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
    ) -> Result<(VerifiedHubClientHistory, Vec<WatchInput>), Refusal> {
        let invalid = || refusal(CLIENT_HISTORY, INVALID);
        let client_key = decode_hex(&self.client_authority_public_key_hex).ok_or_else(invalid)?;
        let client_fingerprint = harw_protocol::onion_rollover::digest(&client_key);
        self.scope
            .matches_client(&self.client_scope, client_fingerprint)
            .map_err(|_| invalid())?;
        let authority = LocatorAuthority::from_trusted_key(
            self.client_scope.authority_id.clone(),
            self.client_scope.authority_version,
            client_key,
        )
        .map_err(|_| invalid())?;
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
        .map_err(|_| invalid())?;
        let genesis = profile.onion().ok_or_else(invalid)?;
        if genesis.host() == hub_locator.host() || genesis.to_string() != self.client_genesis_onion
        {
            return Err(invalid());
        }
        // Public Client recipient enrollment is needed only for read-only
        // replay. The Hub keeps its separately pinned authenticated identity.
        let recipient = NodeIdentity {
            node_id: NodeId::try_from_str(&self.client_scope.recipient_node)
                .map_err(|_| invalid())?,
            public_key: decode_hex(&self.client_recipient_public_key_hex).ok_or_else(invalid)?,
            key_ref: String::new(),
        };
        let enrollment = RolloverEnrollment::from_trusted_profile(
            self.client_scope.clone(),
            &profile,
            &recipient,
            authority,
            LocatorGeneration::FIRST,
        )
        .map_err(|_| invalid())?;
        let mut watched = Vec::new();
        let bundle = if let Some(path) = self.client_history_file.as_deref() {
            let limit = MAX_RECOVERY_BUNDLE_BYTES as u64;
            // Before the first Commit there may be no history yet. Only the
            // genesis lane accepts that, and it watches for the first one.
            let read = if self.genesis_proof_file.is_some() {
                WatchInput::read_optional(path, limit)
            } else {
                WatchInput::read(path, limit).map(|(bytes, watch)| (Some(bytes), watch))
            };
            let (bytes, watch) = read.map_err(|message| refusal(INPUT, message))?;
            watched.push(watch);
            bytes
                .map(|bytes| RecoveryBundle::from_json(&bytes))
                .transpose()
                .map_err(|_| invalid())?
        } else {
            None
        };
        let history = enrollment
            .verify_hub_observer_history(bundle.as_ref())
            .map_err(|_| invalid())?;
        Ok((history, watched))
    }
}

fn require_current(watched: &[WatchInput]) -> Result<(), Refusal> {
    if watched.iter().all(WatchInput::is_current) {
        Ok(())
    } else {
        Err(refusal(INPUT, SOURCE_ERROR))
    }
}

/// Keep only the identity of public signed inputs. Replacing or modifying an
/// input after admission ends that activation and its prepared connections.
/// An absent stamp watches for the file to appear.
pub(super) struct WatchInput {
    path: PathBuf,
    stamp: Option<FileStamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    pub(super) fn read(path: &Path, limit: u64) -> Result<(Vec<u8>, Self), &'static str> {
        let (parent, file, stamp) = open_input(path)?.ok_or(SOURCE_ERROR)?;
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
                stamp: Some(stamp),
            },
        ))
    }

    /// Like `read`, but an absent file is a watched state of its own. An
    /// unsafe or unreadable file still refuses.
    pub(super) fn read_optional(
        path: &Path,
        limit: u64,
    ) -> Result<(Option<Vec<u8>>, Self), &'static str> {
        if observe(path)?.is_none() {
            let absent = Self {
                path: path.into(),
                stamp: None,
            };
            return Ok((None, absent));
        }
        let (bytes, watch) = Self::read(path, limit)?;
        Ok((Some(bytes), watch))
    }

    pub(super) fn is_current(&self) -> bool {
        observe(&self.path) == Ok(self.stamp)
    }
}

/// `None` only when the file itself is absent in its private directory.
fn observe(path: &Path) -> Result<Option<FileStamp>, &'static str> {
    Ok(open_input(path)?.map(|(_, _, stamp)| stamp))
}

fn open_input(path: &Path) -> Result<Option<(File, File, FileStamp)>, &'static str> {
    if !plain_absolute(path) {
        return Err(SOURCE_ERROR);
    }
    let parent = private_directory(path.parent().ok_or(SOURCE_ERROR)?).ok_or(SOURCE_ERROR)?;
    let name = Path::new(path.file_name().ok_or(SOURCE_ERROR)?);
    let file = match open_beneath(parent.as_fd(), name, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(SOURCE_ERROR),
    };
    ensure_private_regular(&file).map_err(|_| SOURCE_ERROR)?;
    let metadata = file.metadata().map_err(|_| SOURCE_ERROR)?;
    if metadata.nlink() != 1 {
        return Err(SOURCE_ERROR);
    }
    Ok(Some((parent, file, FileStamp::from(metadata))))
}

/// State of every input before an admission attempt. An unsafe input is a
/// state too, so repairing it counts as a change.
pub(super) struct InputBaseline(Vec<(PathBuf, Option<Option<FileStamp>>)>);

impl InputBaseline {
    pub(super) fn capture(paths: &[PathBuf]) -> Self {
        Self(
            paths
                .iter()
                .map(|path| (path.clone(), observe(path).ok()))
                .collect(),
        )
    }

    fn is_current(&self) -> bool {
        self.0
            .iter()
            .all(|(path, state)| observe(path).ok() == *state)
    }
}

pub(super) async fn wait_for_change(inputs: Vec<Arc<WatchInput>>) {
    if inputs.is_empty() {
        std::future::pending::<()>().await;
    }
    poll_while(move || inputs.iter().all(|input| input.is_current())).await;
}

pub(super) async fn wait_for_replacement(baseline: InputBaseline) {
    poll_while(move || baseline.is_current()).await;
}

async fn poll_while(current: impl Fn() -> bool + Send + Sync + 'static) {
    let current = Arc::new(current);
    loop {
        let check = Arc::clone(&current);
        if !matches!(tokio::task::spawn_blocking(move || check()).await, Ok(true)) {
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

    fn write_private(path: &Path, bytes: &[u8]) -> TestResult {
        fs::write(path, bytes).map_err(ctx("fixture file"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(ctx("fixture mode"))
    }

    #[test]
    fn absent_input_is_watched_and_an_unsafe_one_is_not_absent() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = temp.path().join("history.json");
        let (bytes, absent) = WatchInput::read_optional(&path, 8).map_err(ctx("absent input"))?;
        assert!(bytes.is_none() && absent.is_current());
        assert!(WatchInput::read(&path, 8).is_err());

        write_private(&path, b"{}")?;
        assert!(!absent.is_current());
        let (bytes, present) = WatchInput::read_optional(&path, 8).map_err(ctx("present input"))?;
        assert!(bytes.as_deref() == Some(b"{}".as_slice()) && present.is_current());
        fs::remove_file(&path).map_err(ctx("remove input"))?;
        assert!(!present.is_current() && absent.is_current());

        std::os::unix::fs::symlink(temp.path().join("missing"), &path)
            .map_err(ctx("create dangling alias"))?;
        assert!(WatchInput::read_optional(&path, 8).is_err());
        assert!(!absent.is_current());
        Ok(())
    }

    #[test]
    fn baseline_notices_replacement_by_identical_bytes() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = temp.path().join("checkpoint.json");
        let next = temp.path().join("next.json");
        let paths = [path.clone(), temp.path().join("missing.json")];
        write_private(&path, b"{}")?;
        let baseline = InputBaseline::capture(&paths);
        assert!(baseline.is_current());
        write_private(&next, b"{}")?;
        fs::rename(&next, &path).map_err(ctx("replace input"))?;
        assert!(!baseline.is_current());
        Ok(())
    }

    #[test]
    fn enrollment_without_a_genesis_proof_keeps_that_lane_off() -> TestResult {
        let digest = |value: u8| vec![value; 32];
        let mut config = serde_json::json!({
            "scope": {
                "deployment": "deployment",
                "client_scope": digest(1),
                "client_authority_key": digest(2),
                "owner_node": "owner",
                "owner_transport_key": digest(3),
                "owner_process_key": digest(4),
                "hub_node": "hub",
                "hub_transport_key": digest(5),
                "hub_onion": "hub.onion:443",
                "observer_authority_id": "observer",
                "observer_authority_version": 1,
                "observer_authority_key": digest(6),
            },
            "client_scope": {
                "deployment": "deployment",
                "service": "client",
                "plane": "client",
                "node": "owner",
                "transport_fingerprint": digest(3),
                "tenant": "tenant",
                "recipient_node": "phone",
                "recipient_fingerprint": digest(7),
                "enrollment_revision": 1,
                "policy_revision": 1,
                "authority_id": "client",
                "authority_version": 1,
            },
            "client_genesis_onion": "owner.onion:443",
            "client_authority_public_key_hex": "00",
            "client_recipient_public_key_hex": "00",
            "observer_public_key_hex": "00",
            "client_history_file": "/private/history.json",
            "signed_checkpoint_file": "/private/checkpoint.json",
            "runtime_directory": "/private/runtime",
            "retention_directory": "/private/retention",
        });
        let observer: ConfiguredObserver =
            serde_json::from_value(config.clone()).map_err(ctx("existing enrollment"))?;
        assert!(observer.genesis_proof_file.is_none());
        assert_eq!(observer.input_paths().count(), 2);
        config["genesis_proof_file"] = "/private/genesis.json".into();
        let observer: ConfiguredObserver =
            serde_json::from_value(config).map_err(ctx("genesis enrollment"))?;
        assert_eq!(observer.input_paths().count(), 3);
        Ok(())
    }
}
