//! Paired listener mount. The local owner publishes one immutable, short-lived
//! Workbench approval per job in the private profile store, under the matching
//! control lock. The remote port has no grant creation or update operation.
use super::*;
use std::{os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};
use harw_protocol::PortError;
use harw_session_host::{SessionHost, membership::UserMembershipResolver};
use harw_types::{ApprovalActor, DeviceId, NodeId, PermissionTier, SessionId, TenantId, WorkspaceId};
use crate::{admin::membership::Registry, personal_uia_grant::active_device,
    personal_uia_provision::open_private, personal_uia_sessions::Sessions};
use super::super::{PeerPolicyGate, RemoteServeConfig, remote_state_dir};

/// Local data only. A dedicated installation key must have been verified
/// during pairing. A package label or general owner key alone is insufficient.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Permit {
    job: WorkId,
    profile: String,
    gateway: NodeId,
    gateway_key: [u8; 32],
    tenant: TenantId,
    user: String,
    device: DeviceId,
    node: NodeId,
    installation_key: [u8; 32],
    membership_revision: u64,
    session: SessionId,
    generation: u32,
    host_epoch: u64,
    workspace: WorkspaceId,
    approval: [u8; 32],
    recipient: [u8; 32],
    issued: Timestamp,
    expires: Timestamp,
    tokens: u64,
    submit: bool,
    status: bool,
    result: bool,
    #[serde(default)]
    pause: bool,
    #[serde(default)]
    resume: bool,
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    resolve: bool,
}

struct Index {
    home: PathBuf,
    remote: PathBuf,
    profile: String,
    gateway: NodeId,
    gateway_key: [u8; 32],
    epoch: u64,
    pins: Arc<PeerPolicyGate>,
    members: Arc<Registry>,
    root: (u64, u64),
    records: Arc<FsJobRecordStore>,
}

const DIRECTORY: &str = "app-adapter-jobs-v1";

pub(in crate::session_serve_remote) fn mount(
    config: &RemoteServeConfig,
    host: &SessionHost,
    members: Arc<Registry>,
    pins: Arc<PeerPolicyGate>,
    gateway: &NodeId,
    public_key: &[u8],
) -> Result<(), HostError> {
    let remote = config.remote_dir();
    if config.private_remote_writer || !pins.bound() || !pins.current()
        || remote_state_dir(&config.home).ok().as_ref() != Some(&remote)
    {
        return Ok(());
    }
    let directory = remote.join(DIRECTORY);
    let anchor = match open_private(&directory) {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(HostError::Revoked),
    };
    let meta = anchor.metadata().map_err(|_| unavailable())?;
    let records = harw_job_store::RecordStore::<StoredJob>::open_existing_ambient(&directory)
        .map_err(|_| unavailable())?.ok_or(HostError::Revoked)?;
    let store = Arc::new(FsJobRecordStore::from_dir(
        records.root_dir().try_clone().map_err(|_| unavailable())?,
    ).map_err(|_| unavailable())?);
    let index = Index {
        home: config.home.clone(), remote,
        profile: harw_home::active_profile_name(&config.home),
        gateway: gateway.clone(),
        gateway_key: harw_node_transport::node_key_fingerprint(public_key)
            .ok_or(HostError::Revoked)?,
        epoch: host.epoch(), pins, members, root: (meta.dev(), meta.ino()),
        records: Arc::clone(&store),
    };
    host.install_app_jobs(Arc::new(Server { index, store }))
}

impl Index {
    fn live(&self, member: &VerifiedUserMembership, permit: &Permit) -> Result<(), HostError> {
        let meta = open_private(&self.remote.join(DIRECTORY))
            .and_then(|file| file.metadata()).map_err(|_| HostError::Revoked)?;
        if self.root != (meta.dev(), meta.ino())
            || !self.pins.current()
            || self.pins.fingerprint(member.node.as_str()) != Some(member.key_fingerprint)
            || harw_home::active_profile_name(&self.home) != self.profile
            || active_device(&self.remote, member)?.tier != PermissionTier::Owner
        {
            return Err(HostError::Revoked);
        }
        let row = harw_session_host::record::RecordStore::new(&self.remote.join("host"))
            .load(&permit.session)?.ok_or(HostError::Revoked)?;
        if row.session_id != permit.session || row.state.is_terminal()
            || row.host_epoch != self.epoch || row.generation != permit.generation
            || !Sessions::review_owner(&row, member)
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn resolve(
        &self, member: &VerifiedUserMembership, request: &Request, bytes: &[u8],
    ) -> Result<(Permit, ApprovedJob), HostError> {
        let p: Permit = serde_json::from_slice(bytes).map_err(|_| HostError::Revoked)?;
        let allowed = match request {
            Request::Submit { .. } => p.submit,
            Request::Status { .. } => p.status,
            Request::Result { .. } => p.result,
            Request::Resolve { .. } => p.result && p.resolve,
            Request::Pause { .. } => p.pause,
            Request::Resume { .. } => p.resume,
            Request::Cancel { .. } => p.cancel,
        };
        let now = Timestamp::now();
        if !allowed || request.job() != &p.job || p.profile != self.profile
            || p.gateway != self.gateway || p.gateway_key != self.gateway_key
            || p.tenant != member.tenant || p.user != member.user_id
            || p.device != member.device || p.node != member.node
            || p.installation_key != member.key_fingerprint
            || p.membership_revision != member.issued_revision
            || p.host_epoch != self.epoch || self.epoch == 0 || p.approval == [0; 32]
            || p.issued > now || p.expires <= now
        {
            return Err(HostError::Revoked);
        }
        let job = ApprovedJob {
            member: member.clone(),
            scope: JobScope::new(member.tenant.clone(), p.workspace.clone(),
                ApprovalActor::Operator { id: format!("device:{}", member.device.as_str()) }),
            id: p.job.clone(),
            binding: blake3::derive_key("harwness.app-adapter.approval.v1", bytes),
            expires: p.expires,
            tokens: p.tokens,
            recipient: p.recipient,
        };
        job.check(now)?;
        Ok((p, job))
    }
}

pub(super) fn read_grant(
    store: &FsJobRecordStore,
    job: &WorkId,
) -> Result<(harw_job_store::RecordLock, Vec<u8>), PortError> {
    let records = store.records();
    let name = format!("grant-{}", job.as_str());
    let read = || records.read_control(&name, 8192)
        .map_err(|_| PortError::Revoked)?.ok_or(PortError::Revoked);
    // Do not create a lock file for each unknown remote ID.
    read()?;
    let hold = records.lock_shared(&name).map_err(|_| PortError::Revoked)?;
    Ok((hold, read()?))
}

impl GrantIndex for Index {
    fn with_current<T>(
        &self,
        member: &VerifiedUserMembership,
        request: &Request,
        effect: impl FnOnce(&ApprovedJob) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let mut effect = Some(effect);
        let mut reply = None;
        self.members.with_endpoint_members(std::slice::from_ref(member), &mut || {
            let (_hold, bytes) = read_grant(&self.records, request.job())?;
            let (permit, job) = self.resolve(member, request, &bytes).map_err(|_| PortError::Revoked)?;
            self.live(member, &permit).map_err(|_| PortError::Revoked)?;
            reply = Some(effect.take().ok_or(PortError::Revoked)?(&job));
            self.live(member, &permit).map_err(|_| PortError::Revoked)?;
            Ok(())
        }).map_err(|_| HostError::Revoked)?;
        reply.ok_or(HostError::Revoked)?
    }
}
