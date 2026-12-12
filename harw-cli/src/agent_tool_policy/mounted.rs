//! The running destination owns these exact local leases and export roots.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use harw_node_transport::NodeIdentity;
use harw_session_host::remote_agents::{AgentEnrollment, RemoteAgents};
use harw_session_host::{SessionHost, ToolGrant, ToolHost};

use super::*;

#[derive(Clone)]
pub(crate) struct MountedLeases {
    node: NodeId,
    node_key: ContentDigest,
    policy: PolicyStamp,
    current: Arc<PolicyCurrent>,
    leases: Vec<MountedLease>,
}

#[derive(Clone)]
struct MountedLease {
    enrollment: AgentEnrollment,
    expires_unix_s: u64,
    deadline: Instant,
}

struct PolicyCurrent {
    root: PathBuf,
    directory: File,
    expected: PolicyStamp,
    human_pins: ContentDigest,
    agent_nodes: HashSet<NodeId>,
    retired: AtomicBool,
}

impl PolicyCurrent {
    fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        let same_directory = owner_directory(&self.root).is_ok_and(|opened| {
            self.directory
                .metadata()
                .ok()
                .zip(opened.metadata().ok())
                .is_some_and(|(original, current)| {
                    original.dev() == current.dev() && original.ino() == current.ino()
                })
        });
        let same_policy = same_directory
            && read_policy_snapshot(&self.directory)
                .is_ok_and(|(_, stamp)| stamp == Some(self.expected));
        let same_pins = same_policy
            && crate::session_serve_remote::read_private_peer_pins(&self.root)
                .is_ok_and(|pins| ContentDigest::of(pins.as_bytes()) == self.human_pins);
        let current = same_pins
            && DeviceRegistry::new(&self.root)
                .scan_bounded(1024 * 1024)
                .is_ok_and(|scan| {
                    scan.rejected.is_empty()
                        && scan
                            .records
                            .iter()
                            .all(|row| !self.agent_nodes.contains(&row.node_id))
                });
        if !current {
            self.retired.store(true, Ordering::Release);
        }
        current && !self.retired.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for MountedLeases {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MountedLeases")
            .field("leases", &self.leases.len())
            .finish_non_exhaustive()
    }
}

pub(crate) fn enable_requested() -> Result<bool, String> {
    match std::env::var_os("HARW_AGENT_INTERNAL_TOOLS") {
        None => Ok(false),
        Some(value) if value == "1" => Ok(true),
        _ => Err("HARW_AGENT_INTERNAL_TOOLS accepts only 1".into()),
    }
}

impl MountedLeases {
    pub(crate) fn load(
        remote: &Path,
        node: NodeId,
        node_key: ContentDigest,
        client: &NodeIdentity,
        internal_pin_is_current: impl Fn(&NodeId, [u8; 32]) -> bool,
    ) -> Result<Option<Self>, String> {
        let directory = owner_directory(remote)?;
        let (policy, stamp) =
            read_policy_snapshot(&directory).map_err(|error| error.to_string())?;
        let policy_stamp = stamp.ok_or("owner-issued readonly agent policy unavailable")?;
        let human_pins = crate::session_serve_remote::read_private_peer_pins(remote)?;
        let human_keys = crate::session_listener::peer_key_fingerprints(&human_pins);
        let devices = DeviceRegistry::new(remote)
            .scan_bounded(1024 * 1024)
            .map_err(|_| "human device registry unavailable")?;
        if !devices.rejected.is_empty() {
            return Err("human device registry is ambiguous".into());
        }
        let now = Instant::now();
        let wall_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock is before the epoch")?;
        let mut keys = BTreeSet::new();
        let mut callers = HashSet::new();
        let mut leases = Vec::new();
        for row in policy.agents {
            let Some(remaining) = Duration::from_secs(row.expires_unix_s)
                .checked_sub(wall_now)
                .filter(|time| !time.is_zero())
            else {
                continue;
            };
            if remaining > Duration::from_secs(3600) {
                return Err("agent lease expiry is outside the authorized window".into());
            }
            let key = valid_key(&row.public_key_hex)?;
            if row.node == node
                || row.node == client.node_id
                || node_key.as_bytes() == &key
                || node_key_fingerprint(&client.public_key) == Some(key)
                || human_keys.contains_key(row.node.as_str())
                || human_keys.values().any(|known| known == &key)
                || devices
                    .records
                    .iter()
                    .any(|device| device.node_id == row.node)
                || !callers.insert(row.node.clone())
                || !keys.insert(key)
            {
                return Err(
                    "standalone agent lease conflicts with an enrolled human or service identity"
                        .into(),
                );
            }
            if !internal_pin_is_current(&row.node, key) {
                return Err(
                    "readonly agent lease needs its exact current internal transport pin".into(),
                );
            }
            validate_readonly_names(&row.tools)?;
            let raw = crate::session_listener::decode_hex(&row.public_key_hex)
                .ok_or("invalid lease key")?;
            let enrollment = AgentEnrollment {
                caller: row.node,
                caller_key: ContentDigest::of(&raw),
                runtime: row.runtime,
                runtime_proof: row.runtime_proof,
                tenant: row.tenant,
                session: row.session,
                workspace: row.workspace,
                tools: ToolGrant::from_names(row.tools),
            };
            leases.push(MountedLease {
                enrollment,
                expires_unix_s: row.expires_unix_s,
                deadline: now
                    .checked_add(remaining)
                    .ok_or("runtime lease monotonic expiry overflow")?,
            });
        }
        if leases.is_empty() {
            return Ok(None);
        }
        let current = Arc::new(PolicyCurrent {
            root: remote.to_path_buf(),
            directory,
            expected: policy_stamp,
            human_pins: ContentDigest::of(human_pins.as_bytes()),
            agent_nodes: callers,
            retired: AtomicBool::new(false),
        });
        if !current.current() {
            return Err("agent tool policy changed during activation".into());
        }
        Ok(Some(Self {
            node,
            node_key,
            policy: policy_stamp,
            current,
            leases,
        }))
    }

    pub(crate) fn tool_host(&self) -> Result<ToolHost, String> {
        read_only::compose(
            &self.current.root,
            &self.node,
            self.leases.iter().map(|lease| {
                (
                    lease.enrollment.tenant.clone(),
                    lease.enrollment.workspace.clone(),
                )
            }),
        )
        .map_err(|error| error.to_string())
    }

    pub(crate) fn bind(&self, host: Arc<SessionHost>) -> Result<Arc<RemoteAgents>, String> {
        let leases = self.leases.clone();
        let live = Arc::new(move |runtime: &RuntimeBinding, session: &SessionId| {
            unix_seconds().is_ok_and(|now| {
                leases.iter().any(|lease| {
                    &lease.enrollment.runtime == runtime
                        && &lease.enrollment.session == session
                        && now < lease.expires_unix_s
                        && Instant::now() < lease.deadline
                })
            })
        });
        let current = self.current.clone();
        RemoteAgents::issue(
            host,
            self.node.clone(),
            self.node_key,
            self.policy.content,
            Arc::new(move || current.current()),
            live,
            self.leases
                .iter()
                .map(|lease| lease.enrollment.clone())
                .collect(),
        )
        .map(Arc::new)
        .map_err(|error| error.to_string())
    }
}
