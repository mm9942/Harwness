//! Separate live Files acceptance. Run as UID 0 inside a delegated user
//! namespace with a fresh private tmpfs over /root. The Linux administration
//! helper is supplied by its packaged absolute path.

use std::os::unix::fs::{DirBuilderExt, MetadataExt};

use harw_node_listener::{DeviceRecord, DeviceRegistry, NodeListener, RegistryIdentityMapper};
use harw_node_transport::{NodeTransportServer, ServerOptions};
use harw_session_ws::WsLimits;
use harw_types::{DeviceId, PermissionTier, TenantId};
use harwness_sdk::CloudFilesError;
use tokio::process::Command;

use super::*;

const TENANT: &str = "owner-root-fixture";
const FILE: &str = "proof.txt";
const CONTENT: &[u8] = b"disposable owner-only Onion export";

fn require_disposable_root() -> TestResult<PathBuf> {
    let uid_map = std::fs::read_to_string("/proc/self/uid_map")?;
    let is_delegated = uid_map.lines().any(|mapping| {
        let fields = mapping.split_whitespace().collect::<Vec<_>>();
        matches!(&fields[..], ["0", parent_uid, "1"]
            if parent_uid.parse::<u32>().is_ok_and(|uid| uid != 0))
    });
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    let fresh_mount = mounts.lines().any(|line| {
        line.split_once(" - ").is_some_and(|(mount, filesystem)| {
            mount.split_whitespace().nth(4) == Some("/root")
                && filesystem.split_whitespace().next() == Some("tmpfs")
        })
    });
    if !rustix::process::geteuid().is_root() || !is_delegated || !fresh_mount {
        return Err(
            "Owner Files requires a delegated user namespace and a private tmpfs mounted at /root"
                .into(),
        );
    }
    let root = Path::new("/root");
    let metadata = std::fs::symlink_metadata(root)?;
    if metadata.uid() != 0 || !metadata.is_dir() {
        return Err("The private root is not owned by the fixture realm".into());
    }
    let helper = PathBuf::from(
        std::env::var_os("HARW_FIXTURE_CLOUD_FILES_BIN")
            .ok_or("Select the packaged harw-cloud-files helper by its absolute path")?,
    );
    if !helper.is_absolute() || !helper.is_file() {
        return Err("The packaged Cloud Files helper path is unavailable".into());
    }
    Ok(helper)
}

async fn admin(helper: &Path, temp: &Path, policy: &Path, node: &str, args: &[&str]) -> TestResult {
    let mut process = Command::new(helper);
    process
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .current_dir(temp)
        .kill_on_drop(true)
        .args(["--owner-root", "--source", node, "--state-dir"])
        .arg(policy)
        .args(args);
    let output = tokio::time::timeout(SHUTDOWN_BUDGET, process.output()).await??;
    if !output.status.success() {
        return Err(format!(
            "disposable Cloud Files policy command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

#[ignore = "requires a delegated UID-0 namespace with a private /root tmpfs, packaged Files helper and live Tor"]
#[tokio::test(flavor = "multi_thread")]
async fn owner_root_files_require_current_owner_on_real_onion() -> TestResult {
    let helper = require_disposable_root()?;
    let root = tempfile::tempdir_in("/tmp")?;
    let public_folder = tempfile::Builder::new()
        .prefix("fleet-files-")
        .tempdir_in("/root")?;
    std::fs::write(public_folder.path().join(FILE), CONTENT)?;
    let folder = public_folder.path().to_path_buf();
    run_fixture(root.path(), move |root, sites| {
        scenario(root, sites, folder, helper)
    })
    .await
}

async fn scenario(
    root: PathBuf,
    sites: Arc<RunningSites>,
    folder: PathBuf,
    helper: PathBuf,
) -> TestResult {
    let publisher = Site::new(&root, "owner-files-worker", Role::Worker)?;
    let owner = TestNode::new("root-files-owner")?;
    let maintainer = TestNode::new("root-files-maintainer")?;
    let owner_device = DeviceId::try_from_str("fixture-owner-device")?;
    let maintainer_device = DeviceId::try_from_str("fixture-maintainer-device")?;
    let share = root.join("cloud-files-v1");
    let node = publisher.binding.node.as_str();
    admin(&helper, &root, &share, node, &["init"]).await?;
    let recipient = |device: &DeviceId, key: &TestNode| -> TestResult<String> {
        Ok(format!(
            "{}={}",
            device.as_str(),
            blake3::Hash::from_bytes(key.fingerprint()?).to_hex()
        ))
    };
    let receive_owner = recipient(&owner_device, &owner)?;
    let receive_maintainer = recipient(&maintainer_device, &maintainer)?;
    admin(
        &helper,
        &root,
        &share,
        node,
        &[
            "share-folder",
            "--path",
            folder.to_str().ok_or("fixture folder path must be UTF-8")?,
            "--label",
            "Owner fixture",
            "--tenant",
            TENANT,
            "--recipient",
            &receive_owner,
            "--recipient",
            &receive_maintainer,
            "--confirm",
        ],
    )
    .await?;

    let state = root.join("files-host");
    let transcripts = root.join("files-transcripts");
    for path in [&state, &transcripts] {
        std::fs::DirBuilder::new().mode(0o700).create(path)?;
    }
    let host = Arc::new(workload::production_session_host(
        &state,
        &transcripts,
        node,
        Arc::new(workload::ParkedTurn::default()),
    )?);
    host.install_owner_root_files(&share, node)?;
    let registry = DeviceRegistry::new(&state);
    let mut pins = PinnedPeers::new();
    for (client, device, tier) in [
        (&owner, &owner_device, PermissionTier::Owner),
        (&maintainer, &maintainer_device, PermissionTier::Maintainer),
    ] {
        pins.pin_identity(&client.local.identity)?;
        registry.enroll(&DeviceRecord {
            node_id: client.local.node_id().clone(),
            device: device.clone(),
            tenant: TenantId::try_from_str(TENANT)?,
            tier,
            revoked: false,
            label: client.local.node_id().as_str().into(),
            approve_optin: false,
        })?;
    }
    let transport = NodeTransportServer::new(
        publisher.node.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        ServerOptions::default(),
    )?;
    let listener = NodeListener::new(
        transport,
        host,
        Arc::new(RegistryIdentityMapper::new(&state)),
        WsLimits::default(),
    );
    workload::publish_listener(
        &sites,
        node,
        publisher.config.clone(),
        listener,
        Arc::new(AtomicBool::new(true)),
    )
    .await?;
    let tor = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        root.join("files-client-state"),
        root.join("files-client-cache"),
    ))?);
    wait_for_publication(&tor, node, &publisher.binding.onion).await?;
    let profile = publisher.profile()?;
    let context = |client: &TestNode| -> TestResult<NodeContext> {
        Ok(
            NodeContext::new(client.credentials()?, std::slice::from_ref(&profile))?
                .with_existing_onion_client(tor.clone()),
        )
    };
    let visit = context(&owner)?.cloud_files(&profile)?.connect().await?;
    let exports = visit.exports().await?;
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].label(), "Owner fixture");
    let listing = visit.list(&exports[0].root(), None).await?;
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].label(), FILE);
    let block = visit
        .download(&listing.entries[0])
        .await?
        .next_block()
        .await?;
    assert!(block.is_final());
    assert_eq!(block.bytes(), CONTENT);

    let non_owner = context(&maintainer)?;
    // Both clients have precise transport pins and share grants. The
    // ordinary SessionPort proves this is a real current enrolled peer.
    RemoteHarwness::builder()
        .onion(&non_owner, &profile)
        .connect()
        .await?;
    match non_owner.cloud_files(&profile)?.connect().await {
        Err(CloudFilesError::NotShared | CloudFilesError::Unsupported) => {}
        Ok(visit) => match visit.exports().await {
            Ok(exports) => assert!(exports.is_empty()),
            Err(CloudFilesError::NotShared | CloudFilesError::Revoked) => {}
            Err(error) => return Err(error.into()),
        },
        Err(error) => return Err(error.into()),
    }

    assert_eq!(registry.mark_revoked(&owner_device)?, 1);
    assert!(matches!(
        visit.exports().await,
        Err(CloudFilesError::NotShared | CloudFilesError::Revoked | CloudFilesError::PeerRevoked)
    ));
    Ok(())
}
