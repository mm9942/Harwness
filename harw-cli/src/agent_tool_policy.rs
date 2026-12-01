//! Local Owner issuance for the dedicated internal agent tools policy.

mod client;
pub(crate) mod mounted;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::{fd::AsFd, unix::fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use harw_node_listener::DeviceRegistry;
use harw_node_transport::node_key_fingerprint;
use harw_protocol::agent_tools::{RuntimeBinding, RuntimeInstanceId, digest};
use harw_session_host::{record::RecordStore, remote_agents::read_only};
use harw_types::{ContentDigest, NodeId, SessionId, TenantId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::cli::{GlobalArgs, ToolGrantAction};

const FILE: &str = "agent-tools-v1.json";
const LOCK: &str = "agent-tools-v1.lock";
const CREDENTIALS: &str = "agent-runtime-custody";
const MAX_BYTES: usize = 96 * 1024;
const MAX_AGENTS: usize = 16;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u8,
    revision: u64,
    agents: Vec<AgentRow>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentRow {
    node: NodeId,
    public_key_hex: String,
    tenant: TenantId,
    session: SessionId,
    workspace: WorkspaceId,
    tools: Vec<String>,
    runtime: RuntimeBinding,
    runtime_proof: ContentDigest,
    expires_unix_s: u64,
}

pub(crate) fn run(global: &GlobalArgs, action: ToolGrantAction) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let remote = crate::session_serve_remote::remote_state_dir(&home)?;
    match action {
        ToolGrantAction::List(target) => return client::run(&home, target, None),
        ToolGrantAction::Run { target, tool, path } => {
            return client::run(&home, target, Some((&tool, path)));
        }
        ToolGrantAction::Issue {
            node,
            public_key,
            tenant,
            session,
            workspace,
            ttl_secs,
            tool,
        } => {
            let node = NodeId::try_from_str(&node).map_err(|error| error.to_string())?;
            let tenant = TenantId::try_from_str(&tenant).map_err(|error| error.to_string())?;
            let session = SessionId::try_from_str(&session).map_err(|error| error.to_string())?;
            let workspace =
                WorkspaceId::try_from_str(&workspace).map_err(|error| error.to_string())?;
            if !(1..=3600).contains(&ttl_secs) {
                return Err("a readonly session lease must last between 1 and 3600 seconds".into());
            }
            let instance = RuntimeInstanceId::new();
            let expires_unix_s = unix_seconds()?
                .checked_add(ttl_secs)
                .ok_or("runtime lease expiry overflow")?;
            let runtime = RuntimeBinding::StandaloneSession {
                instance: instance.clone(),
            };
            let mut proof = zeroize::Zeroizing::new([0; 32]);
            getrandom::fill(proof.as_mut()).map_err(|_| "agent credential entropy unavailable")?;
            let row = AgentRow {
                node,
                public_key_hex: read_public_key(&public_key)?,
                tenant,
                session,
                workspace,
                tools: tool,
                runtime,
                runtime_proof: ContentDigest::of(proof.as_ref()),
                expires_unix_s,
            };
            let credential = issue(&remote, row, &proof)?;
            if global.json {
                println!(
                    "{}",
                    serde_json::json!({"issued": true, "runtime_instance": instance.as_str(), "expires_unix_s": expires_unix_s, "local_credential_file": credential})
                );
            } else {
                println!(
                    "Agentenfreigabe für Laufzeitinstanz {} bis Unix-Zeit {expires_unix_s} gespeichert. Privater Laufzeitnachweis {}",
                    instance.as_str(),
                    credential.display()
                );
            }
        }
        ToolGrantAction::Revoke { node } => {
            let node = NodeId::try_from_str(&node).map_err(|error| error.to_string())?;
            revoke(&remote, &node)?;
            if global.json {
                println!("{}", serde_json::json!({"revoked": true}));
            } else {
                println!("Agentenfreigabe widerrufen.");
            }
        }
    }
    Ok(())
}

fn unix_seconds() -> Result<u64, &'static str> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "trusted runtime lease clock unavailable")
}

fn owner_directory(path: &Path) -> Result<File, String> {
    let dir = File::from(
        harw_fsutil::open_dir_nofollow(path)
            .map_err(|_| "private Owner profile state unavailable")?,
    );
    harw_fsutil::ensure_owned_directory(&dir)
        .map_err(|_| "agent tool policy requires the Unix Owner account")?;
    if dir.metadata().map_err(|error| error.to_string())?.mode() & 0o077 != 0 {
        return Err("agent tool policy requires private Owner profile state".into());
    }
    Ok(dir)
}

fn read_public_key(path: &Path) -> Result<String, String> {
    let file = harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only())
        .map_err(|_| "agent public key is unreadable")?;
    if !file
        .metadata()
        .map_err(|_| "agent public key is unreadable")?
        .is_file()
    {
        return Err("agent public key must be a regular file".into());
    }
    let mut text = String::new();
    file.take(4097)
        .read_to_string(&mut text)
        .map_err(|_| "invalid agent public key encoding")?;
    if text.len() > 4096 {
        return Err("agent public key exceeds 4096 bytes".into());
    }
    let key = text.trim().to_ascii_lowercase();
    valid_key(&key)?;
    Ok(key)
}

fn valid_key(key: &str) -> Result<[u8; 32], String> {
    crate::session_listener::decode_hex(key)
        .and_then(|bytes| node_key_fingerprint(&bytes))
        .ok_or_else(|| "invalid agent ML-DSA-65 public key".into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PolicyStamp {
    content: ContentDigest,
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

fn read_policy(dir: &File) -> io::Result<Policy> {
    read_policy_snapshot(dir).map(|(policy, _)| policy)
}

fn read_policy_snapshot(dir: &File) -> io::Result<(Policy, Option<PolicyStamp>)> {
    let name = Path::new(FILE);
    let file =
        match harw_fsutil::open_beneath(dir.as_fd(), name, harw_fsutil::OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((
                    Policy {
                        version: 1,
                        revision: 0,
                        agents: Vec::new(),
                    },
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
    harw_fsutil::ensure_private_regular(&file)?;
    let before = file.metadata()?;
    if before.nlink() != 1 || before.len() > MAX_BYTES as u64 {
        return Err(io::Error::other(
            "agent policy must be a bounded private file",
        ));
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if bytes.len() as u64 != before.len()
        || after.len() != before.len()
        || after.nlink() != 1
        || after.ctime() != before.ctime()
        || after.ctime_nsec() != before.ctime_nsec()
        || !harw_fsutil::same_file_at(dir.as_fd(), name, &file)?
    {
        return Err(io::Error::other("agent tool policy changed during read"));
    }
    let policy: Policy = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if policy.version != 1 || policy.agents.len() > MAX_AGENTS {
        return Err(io::Error::other("unsupported agent tool policy"));
    }
    let stamp = PolicyStamp {
        content: ContentDigest::of(&bytes),
        dev: after.dev(),
        ino: after.ino(),
        ctime: after.ctime(),
        ctime_nsec: after.ctime_nsec(),
    };
    Ok((policy, Some(stamp)))
}

fn lock_policy(dir: &File) -> Result<File, String> {
    let lock = harw_fsutil::open_beneath(
        dir.as_fd(),
        Path::new(LOCK),
        harw_fsutil::OpenMode::append_create(0o600),
    )
    .map_err(|error| error.to_string())?;
    harw_fsutil::ensure_private_regular(&lock).map_err(|error| error.to_string())?;
    if lock.metadata().map_err(|error| error.to_string())?.nlink() != 1 {
        return Err("agent policy lock must be private".into());
    }
    lock.try_lock()
        .map_err(|_| "agent policy is already being edited")?;
    Ok(lock)
}

fn persist(remote: &Path, policy: &mut Policy) -> Result<(), String> {
    policy.revision = policy
        .revision
        .checked_add(1)
        .ok_or("agent policy revision exhausted")?;
    let bytes = serde_json::to_vec_pretty(&policy).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err("agent policy capacity exceeded".into());
    }
    harw_fsutil::write_atomic(
        &remote.join(FILE),
        &bytes,
        harw_fsutil::AtomicWriteOptions::private(),
    )
    .map_err(|error| error.to_string())
}

fn validate_readonly_names(tools: &[String]) -> Result<(), String> {
    if tools.is_empty()
        || row
            .tools
            .iter()
            .any(|tool| !matches!(tool.as_str(), "fs.read" | "fs.list"))
        || tools.iter().collect::<BTreeSet<_>>().len() != tools.len()
    {
        return Err("exact fs.read/fs.list grants are required".into());
    }
    Ok(())
}

fn issue(remote: &Path, row: AgentRow, proof: &[u8; 32]) -> Result<PathBuf, String> {
    let dir = owner_directory(remote)?;
    let _lock = lock_policy(&dir)?;
    let mut policy = read_policy(&dir).map_err(|error| error.to_string())?;
    if policy.agents.len() >= MAX_AGENTS {
        return Err("agent policy capacity exceeded".into());
    }
    validate_readonly_names(&row.tools)?;
    let key = valid_key(&row.public_key_hex)?;
    let human_pins = crate::session_serve_remote::read_private_peer_pins(remote)?;
    let human_keys = crate::session_listener::peer_key_fingerprints(&human_pins);
    let devices = DeviceRegistry::new(remote)
        .scan_bounded(1024 * 1024)
        .map_err(|_| "human device registry unavailable")?;
    if !devices.rejected.is_empty()
        || devices
            .records
            .iter()
            .any(|device| device.node_id == row.node)
        || human_keys.contains_key(row.node.as_str())
        || human_keys.values().any(|human| human == &key)
        || policy.agents.iter().any(|agent| {
            agent.node == row.node
                || valid_key(&agent.public_key_hex).map_or(true, |prior| prior == key)
        })
    {
        return Err("agent credential conflicts with a node or enrolled human credential".into());
    }
    let record = RecordStore::new(&remote.join("host"))
        .load(&row.session)
        .map_err(|_| "hosted session state unavailable")?
        .ok_or("hosted session not found")?;
    if record.tenant.as_ref() != Some(&row.tenant)
        || record.workspace.as_deref() != Some(row.workspace.as_str())
        || record.state.is_terminal()
    {
        return Err("hosted session does not match the exact tenant and workspace".into());
    }
    read_only::compose(
        remote,
        &row.node,
        [(row.tenant.clone(), row.workspace.clone())],
    )
    .map_err(|_| "the configured readonly workspace export is unavailable")?;
    let custody = remote.join(CREDENTIALS);
    crate::session_serve::private_dir(&custody)?;
    let custody_fd = owner_directory(&custody)?;
    let credential_name = proof_filename(&row)?;
    let mut credential = harw_fsutil::open_beneath(
        custody_fd.as_fd(),
        Path::new(&credential_name),
        harw_fsutil::OpenMode::write_create_new(0o600),
    )
    .map_err(|_| "the exact runtime credential already exists or its custody is unavailable")?;
    let credential_path = custody.join(credential_name);
    let result = (|| {
        credential
            .write_all(proof)
            .and_then(|()| credential.sync_all())
            .map_err(|_| "runtime credential could not be stored")?;
        custody_fd
            .sync_all()
            .map_err(|_| "runtime credential custody could not be synchronized")?;
        policy.agents.push(row);
        persist(remote, &mut policy)
    })();
    if let Err(error) = result {
        // If persistence failed after publication, keep the already issued
        // credential. Removing it would leave an enabled but undeliverable row.
        if read_policy(&dir).is_ok_and(|found| {
            !found
                .agents
                .iter()
                .any(|row| row.runtime_proof == ContentDigest::of(proof))
        }) {
            let _ = std::fs::remove_file(&credential_path);
        }
        return Err(error);
    }
    Ok(credential_path)
}

fn proof_filename(row: &AgentRow) -> Result<String, String> {
    digest(&(&row.node, &row.runtime))
        .map(|digest| digest.to_string())
        .map_err(|error| error.to_string())
}

fn revoke(remote: &Path, node: &NodeId) -> Result<(), String> {
    let dir = owner_directory(remote)?;
    let _lock = lock_policy(&dir)?;
    let mut policy = read_policy(&dir).map_err(|error| error.to_string())?;
    let position = policy
        .agents
        .iter()
        .position(|agent| &agent.node == node)
        .ok_or("agent node is not issued")?;
    let row = policy.agents.remove(position);
    persist(remote, &mut policy)?;
    let custody = remote.join(CREDENTIALS);
    if owner_directory(&custody).is_ok() {
        let _ = std::fs::remove_file(custody.join(proof_filename(&row)?));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use harw_node_transport::NodeIdentity;
    use harw_protocol::session_wire::HostedState;
    use harw_session_host::record::HostedSessionRecord;

    use super::*;

    #[test]
    fn owner_policy_issues_a_private_exact_lease_and_revokes_its_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let remote = root.path();
        std::fs::create_dir_all(remote.join("agent-tool-exports/acme/docs"))?;
        let peers = remote.join(crate::session_listener::PEERS_FILE);
        harw_fsutil::write_atomic(&peers, b"", harw_fsutil::AtomicWriteOptions::private())?;
        let store = RecordStore::new(&remote.join("host"));
        std::fs::create_dir_all(store.root())?;
        let session = SessionId::new();
        let tenant = TenantId::try_from_str("acme")?;
        let workspace = WorkspaceId::try_from_str("docs")?;
        store.save(&HostedSessionRecord {
            session_id: session.clone(),
            tenant: Some(tenant.clone()),
            owner_principal: "uid:fixture".into(),
            fresh_human_origin: true,
            creator_execution: None,
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace: Some("docs".into()),
            title: None,
            created_at: jiff::Timestamp::UNIX_EPOCH,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            state: HostedState::Idle,
            host_epoch: 4,
            generation: 1,
            owner_agent: None,
            tool_agents: Vec::new(),
        })?;
        let node = NodeId::try_from_str("dedicated-agent")?;
        let make_row = |scope: TenantId| -> Result<AgentRow, Box<dyn std::error::Error>> {
            Ok(AgentRow {
                node: node.clone(),
                public_key_hex: "01".repeat(1952),
                tenant: scope,
                session: session.clone(),
                workspace: workspace.clone(),
                tools: vec!["fs.read".into()],
                runtime: RuntimeBinding::StandaloneSession {
                    instance: RuntimeInstanceId::new(),
                },
                runtime_proof: ContentDigest::of(&[5; 32]),
                expires_unix_s: unix_seconds()? + 300,
            })
        };
        assert!(
            issue(
                remote,
                make_row(TenantId::try_from_str("foreign")?)?,
                &[5; 32]
            )
            .is_err()
        );
        let credential_path = issue(remote, make_row(tenant)?, &[5; 32])?;
        let metadata = std::fs::metadata(&credential_path)?;
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&credential_path)?, [5; 32]);
        let directory = owner_directory(remote)?;
        let (policy, before) = read_policy_snapshot(&directory)?;
        assert_eq!(policy.agents.len(), 1);
        assert_eq!(policy.revision, 1);
        let server = NodeId::try_from_str("standalone-gateway")?;
        let client = NodeIdentity {
            node_id: NodeId::try_from_str("human-client")?,
            key_ref: "fixture-public-key".into(),
            public_key: vec![3; 1952],
        };
        let server_key = ContentDigest::of(&[2; 1952]);
        assert!(
            mounted::MountedLeases::load(remote, server.clone(), server_key, &client, |_, _| false)
                .is_err()
        );
        let expected = *ContentDigest::of(&[1; 1952]).as_bytes();
        let mounted = mounted::MountedLeases::load(
            remote,
            server.clone(),
            server_key,
            &client,
            |caller, key| caller == &node && key == expected,
        )?
        .ok_or("valid lease did not load")?;
        assert_eq!(mounted.tool_host()?.node(), Some(server.as_str()));
        revoke(remote, &node)?;
        assert!(!credential_path.exists());
        let (policy, after) = read_policy_snapshot(&directory)?;
        assert_eq!(policy.revision, 2);
        assert!(policy.agents.is_empty());
        assert!(before != after);
        Ok(())
    }
}
