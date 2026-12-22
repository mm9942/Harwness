//! Admission for profiled native executables. A signed executable and a
//! locally allowlisted artifact are prerequisites. Neither is proof that
//! any listener, worker attempt, runtime credential or connection is live.
use std::{
    fs::File,
    io::Read as _,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_agent_artifact::{ArtifactDigest, TransportProfile};
use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_types::{ContentDigest, NodeId};
use serde::Deserialize;

use crate::{RuntimeError, RuntimeResult};

#[cfg(feature = "eop-agent-outbound")]
mod worker;
#[cfg(feature = "eop-agent-outbound")]
pub use worker::{MountedNetworkWorker, NetworkMountEvidence};
#[cfg(feature = "eop-client-gateway")]
mod gateway;
#[cfg(feature = "eop-client-gateway")]
pub(crate) use gateway::GatewayMountEvidence;
#[cfg(feature = "eop-client-gateway")]
pub use gateway::GatewayRoute;
#[cfg(feature = "eop-dual-plane")]
mod dispatch;
#[cfg(feature = "eop-dual-plane")]
pub use dispatch::RemoteChildDispatch;

const MAX_SETTINGS: u64 = 256 * 1024;
const MAX_EXECUTABLE: u64 = 2 * 1024 * 1024 * 1024;

fn refused() -> RuntimeError {
    RuntimeError::Config {
        detail: "native transport deployment, publisher or current scoped grant unavailable".into(),
    }
}

fn now_ms() -> Option<u64> {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).ok()
}

fn directory(path: &Path) -> Option<(u64, u64)> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let file = File::from(open_dir_nofollow(path).ok()?);
    ensure_owned_directory(&file).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.mode() & 0o077 == 0).then_some((metadata.dev(), metadata.ino()))
}

type Revision = (u64, u64, u64, i64, i64, i64, i64);

struct Pin {
    path: PathBuf,
    parent: (u64, u64),
    revision: Revision,
    digest: Option<ContentDigest>,
}

impl Pin {
    fn open(path: &Path) -> Option<(Self, File)> {
        let parent = directory(path.parent()?)?;
        let root = open_dir_nofollow(Path::new("/")).ok()?;
        let file = open_beneath(
            root.as_fd(),
            path.strip_prefix("/").ok()?,
            OpenMode::read_only(),
        )
        .ok()?;
        ensure_private_regular(&file).ok()?;
        let meta = file.metadata().ok()?;
        if meta.nlink() != 1 {
            return None;
        }
        let revision = (
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        );
        Some((
            Self {
                path: path.to_owned(),
                parent,
                revision,
                digest: None,
            },
            file,
        ))
    }

    fn read(path: &Path, max: u64) -> Option<(Self, Vec<u8>)> {
        let (mut pin, file) = Self::open(path)?;
        if pin.revision.2 > max {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes).ok()?;
        pin.digest = Some(ContentDigest::of(&bytes));
        (bytes.len() as u64 == pin.revision.2 && pin.current()).then_some((pin, bytes))
    }

    fn current(&self) -> bool {
        Self::open(&self.path)
            .is_some_and(|(pin, _)| pin.parent == self.parent && pin.revision == self.revision)
    }
}

/// Each native flavor is allowed only its own entry. An approved client
/// cannot start a listener, and no deployment profile grants Hub execution.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Entry {
    Client {
        alias: String,
        node: NodeId,
        caller: NodeId,
        key: ContentDigest,
        locator: String,
        peers: ContentDigest,
    },
    Gateway {
        node: NodeId,
        key: ContentDigest,
        locator: String,
        generation: NonZeroU64,
        peers: ContentDigest,
        internal_settings: Option<ContentDigest>,
        child_policy: Option<ContentDigest>,
        always_on: bool,
    },
    Worker {
        settings: ContentDigest,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    version: u8,
    deployment: String,
    profile: TransportProfile,
    bundle: ArtifactDigest,
    executable: ArtifactDigest,
    agent: String,
    publisher: ContentDigest,
    valid_until_ms: NonZeroU64,
    entry: Entry,
}

impl Selection {
    fn allows(&self, bundle: &ArtifactDigest, agent: &str, profile: TransportProfile) -> bool {
        self.version == 1
            && self.deployment == "coding"
            && self.profile == profile
            && &self.bundle == bundle
            && self.agent == agent
            && !agent.is_empty()
            && matches!(
                (&self.entry, profile),
                (Entry::Client { .. }, TransportProfile::Client)
                    | (
                        Entry::Gateway {
                            internal_settings: None,
                            child_policy: None,
                            always_on: true,
                            ..
                        },
                        TransportProfile::ClientGateway
                    )
                    | (
                        Entry::Gateway {
                            internal_settings: Some(_),
                            always_on: true,
                            ..
                        },
                        TransportProfile::DualPlane
                    )
                    | (
                        Entry::Worker { .. },
                        TransportProfile::AgentOutbound | TransportProfile::AgentPeer
                    )
            )
    }
}

/// Public, stable publisher statement for this exact executable and bundle.
/// Deployment-specific paths and credentials never enter the binary.
pub fn publisher_statement(
    profile: TransportProfile,
    bundle: ArtifactDigest,
    executable: ArtifactDigest,
    agent: &str,
) -> RuntimeResult<Vec<u8>> {
    serde_json::to_vec(&("harw.eop.native/v1", profile, bundle, executable, agent))
        .map_err(|_| refused())
}

fn executable() -> Option<ArtifactDigest> {
    // Bind the running kernel image, not a path supplied by argv or by
    // the deployment document. Stream large release executables.
    let mut image = File::open("/proc/self/exe").ok()?;
    let metadata = image.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_EXECUTABLE || metadata.len() == 0 {
        return None;
    }
    let mut hash = blake3::Hasher::new();
    let size = std::io::copy(&mut (&mut image).take(MAX_EXECUTABLE + 1), &mut hash).ok()?;
    (size == metadata.len()).then(|| ArtifactDigest::from_bytes(*hash.finalize().as_bytes()))
}

/// An immutable allowlist entry and independently pinned publisher. Recheck
/// it both at mount and when beginning a new operation.
pub struct Deployment {
    selection: Selection,
    pins: Vec<Pin>,
    deadline: Instant,
}

impl Deployment {
    /// Resolve an explicitly versioned bundle against operator-owned files.
    /// No bootstrap, network connection or application work happens here.
    pub fn load(
        bundle: &ArtifactDigest,
        agent: &str,
        profile: TransportProfile,
    ) -> RuntimeResult<Self> {
        let selected =
            super::selected_deployed_transport(Some(super::TransportManifest::new(profile)))?;
        if selected != Some(profile) {
            return Err(refused());
        }
        Self::open(bundle, agent, profile).ok_or_else(refused)
    }

    fn open(bundle: &ArtifactDigest, agent: &str, profile: TransportProfile) -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("HARW_EMBEDDED_TRANSPORT_CONFIG")?);
        let publisher = PathBuf::from(std::env::var_os("HARW_EMBEDDED_PUBLISHER_KEY")?);
        let (config_pin, raw) = Pin::read(&path, MAX_SETTINGS)?;
        let selection: Selection = serde_json::from_slice(&raw).ok()?;
        let now = now_ms()?;
        let deadline = Instant::now().checked_add(Duration::from_millis(
            selection.valid_until_ms.get().checked_sub(now)?,
        ))?;
        if !selection.allows(bundle, agent, profile) {
            return None;
        }
        let (publisher_pin, key) = Pin::read(&publisher, 1952)?;
        let (signature_pin, proof) = Pin::read(&path.parent()?.join("artifact.sig"), 3309)?;
        if key.len() != 1952
            || proof.len() != 3309
            || selection.publisher != ContentDigest::of(&key)
            || executable()? != selection.executable
        {
            return None;
        }
        let statement = publisher_statement(profile, *bundle, selection.executable, agent).ok()?;
        UnparsedPublicKey::new(&ML_DSA_65, &key)
            .verify(&statement, &proof)
            .ok()?;
        let admitted = Self {
            selection,
            deadline,
            pins: vec![config_pin, publisher_pin, signature_pin],
        };
        admitted.current().then_some(admitted)
    }

    /// The caller still has to resolve the actual authenticated route and
    /// apply its own per-operation grants.
    #[must_use]
    pub fn entry(&self) -> &Entry {
        &self.selection.entry
    }

    #[must_use]
    pub fn profile(&self) -> TransportProfile {
        self.selection.profile
    }

    #[must_use]
    pub fn current(&self) -> bool {
        Instant::now() < self.deadline
            && now_ms().is_some_and(|now| now < self.selection.valid_until_ms.get())
            && self.pins.iter().all(Pin::current)
    }

    /// Pin an additional independently authorized service file for the
    /// lifetime of this deployment. A replacement requires a fresh start.
    pub fn retain(&mut self, path: &Path, digest: ContentDigest) -> RuntimeResult<()> {
        self.material(path, digest).map(|_| ())
    }

    fn material(&mut self, path: &Path, digest: ContentDigest) -> RuntimeResult<Vec<u8>> {
        let (pin, bytes) = Pin::read(path, MAX_SETTINGS).ok_or_else(refused)?;
        if ContentDigest::of(&bytes) != digest || !self.current() {
            return Err(refused());
        }
        self.pins.push(pin);
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};
    use std::{fs, os::unix::fs::PermissionsExt as _};

    fn selection() -> Selection {
        Selection {
            version: 1,
            deployment: "coding".into(),
            profile: TransportProfile::ClientGateway,
            bundle: ArtifactDigest::of(b"bundle"),
            executable: ArtifactDigest::of(b"running image"),
            agent: "ui@1".into(),
            publisher: ContentDigest::of(b"issuer"),
            valid_until_ms: NonZeroU64::MAX,
            entry: Entry::Gateway {
                node: NodeId::from_str("gateway"),
                key: ContentDigest::of(b"key"),
                locator: "pinned".into(),
                generation: NonZeroU64::MIN,
                peers: ContentDigest::of(b"peers"),
                internal_settings: None,
                child_policy: None,
                always_on: true,
            },
        }
    }

    #[test]
    fn publisher_statement_is_bound_to_the_binary_and_not_authority_to_mount() -> TestResult {
        let mut selected = selection();
        let profile = selected.profile;
        let bundle = selected.bundle;
        let executable = selected.executable;
        let message = publisher_statement(profile, bundle, executable, "ui@1")?;
        assert_ne!(
            message,
            publisher_statement(profile, bundle, ArtifactDigest::of(b"other"), "ui@1")?
        );
        assert_ne!(
            message,
            publisher_statement(profile, bundle, executable, "other")?
        );
        assert_ne!(
            message,
            publisher_statement(TransportProfile::DualPlane, bundle, executable, "ui@1")?
        );
        assert!(selected.allows(&bundle, "ui@1", profile));
        assert!(!selected.allows(&bundle, "other", profile));
        assert!(!selected.allows(&executable, "ui@1", profile));
        selected.deployment = "cloud-hub".into();
        assert!(!selected.allows(&bundle, "ui@1", profile));
        selected.deployment = "coding".into();
        selected.profile = TransportProfile::DualPlane;
        assert!(!selected.allows(&bundle, "ui@1", selected.profile));
        if let Entry::Gateway {
            internal_settings, ..
        } = &mut selected.entry
        {
            *internal_settings = Some(ContentDigest::of(b"separate internal enrollment"));
        }
        assert!(selected.allows(&bundle, "ui@1", selected.profile));
        selected.profile = profile;
        assert!(!selected.allows(&bundle, "ui@1", profile));
        Ok(())
    }

    #[test]
    fn identical_replacement_or_hardlink_retires_deployment_pin() -> TestResult {
        let temp = tempfile::tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let path = temp.path().join("deployment");
        let next = temp.path().join("replacement");
        for file in [&path, &next] {
            fs::write(file, b"exact")?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        }
        let (original, _) = Pin::read(&path, 5).ok_or(TestError::Missing("pin"))?;
        assert!(original.current());
        assert!(Pin::read(&path, 4).is_none());
        fs::rename(&next, &path)?;
        assert!(!original.current());
        let (replaced, _) = Pin::read(&path, 5).ok_or(TestError::Missing("new pin"))?;
        fs::hard_link(&path, &next)?;
        assert!(!replaced.current());
        assert!(Pin::read(&next, 5).is_none());
        Ok(())
    }
}
