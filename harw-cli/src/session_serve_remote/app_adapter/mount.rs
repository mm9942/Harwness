//! Paired listener mount. The local owner publishes one immutable, short-lived
//! Workbench approval per job in the private profile store, under the matching
//! control lock. The remote port has no grant creation or update operation.
use super::*;
pub(in crate::session_serve_remote) mod companion;
pub(in crate::session_serve_remote) mod issuance;
pub(in crate::session_serve_remote) mod gateway;
pub(in crate::session_serve_remote) mod offer;
use std::{os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};
use harw_protocol::PortError;
use harw_session_host::{SessionHost, membership::UserMembershipResolver};
use harw_types::{ApprovalActor, DeviceId, NodeId, PermissionTier, SessionId, TenantId, WorkspaceId};
use crate::{admin::membership::Registry, personal_uia_grant::active_device,
    personal_uia_provision::open_private, personal_uia_sessions::Sessions};
use super::super::{PeerPolicyGate, RemoteServeConfig, remote_state_dir};

/// Local data only. A dedicated installation key must have been verified
/// during pairing. A package label or general owner key alone is insufficient.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::session_serve_remote) struct Permit {
    pub(in crate::session_serve_remote) job: WorkId,
    pub(in crate::session_serve_remote) profile: String,
    pub(in crate::session_serve_remote) gateway: NodeId,
    pub(in crate::session_serve_remote) gateway_key: [u8; 32],
    pub(in crate::session_serve_remote) tenant: TenantId,
    pub(in crate::session_serve_remote) user: String,
    pub(in crate::session_serve_remote) device: DeviceId,
    pub(in crate::session_serve_remote) node: NodeId,
    pub(in crate::session_serve_remote) installation_key: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::session_serve_remote) association: Option<[u8; 32]>,
    pub(in crate::session_serve_remote) partition: [u8; 32],
    pub(in crate::session_serve_remote) signer: [u8; 32],
    pub(in crate::session_serve_remote) single_literal_slot: Option<std::num::NonZeroU64>,
    pub(in crate::session_serve_remote) page: Option<harw_protocol::app_adapter::page::PageProjection>,
    pub(in crate::session_serve_remote) membership_revision: u64,
    pub(in crate::session_serve_remote) session: SessionId,
    pub(in crate::session_serve_remote) generation: u32,
    pub(in crate::session_serve_remote) host_epoch: u64,
    pub(in crate::session_serve_remote) workspace: WorkspaceId,
    pub(in crate::session_serve_remote) workbench_revision: harw_types::ContentDigest,
    pub(in crate::session_serve_remote) approval: [u8; 32],
    pub(in crate::session_serve_remote) reviewed_stage: [u8; 32],
    pub(in crate::session_serve_remote) recipient: [u8; 32],
    pub(in crate::session_serve_remote) issued: Timestamp,
    pub(in crate::session_serve_remote) expires: Timestamp,
    pub(in crate::session_serve_remote) tokens: u64,
    pub(in crate::session_serve_remote) submit: bool,
    pub(in crate::session_serve_remote) status: bool,
    pub(in crate::session_serve_remote) result: bool,
    #[serde(default)]
    pub(in crate::session_serve_remote) pause: bool,
    #[serde(default)]
    pub(in crate::session_serve_remote) resume: bool,
    #[serde(default)]
    pub(in crate::session_serve_remote) cancel: bool,
    #[serde(default)]
    pub(in crate::session_serve_remote) resolve: bool,
}

// Short-lived server memory only. The durable permit alone cannot attach a
// new port, and the weak visit cannot prolong the lifetime of the old port.
#[derive(Clone)]
struct Attachment {
    job: WorkId,
    authority: Arc<issuance::LiveGrant>,
    companion: Option<Arc<companion::Session>>,
    visit: AppJobVisit,
    expires: Timestamp,
    original: bool,
}

// Reattaching a different reviewed connection restores observation, delivery
// and cancellation only. A replacement cannot put the old job back in Ready.
fn allowed_on_visit(original: bool, request: &Request) -> bool {
    original || matches!(request, Request::Status { .. } | Request::Result { .. }
        | Request::Resolve { .. } | Request::Cancel { .. })
}

type Visits = std::sync::Mutex<std::collections::BTreeMap<[u8; 32], Attachment>>;

#[derive(Clone)]
struct Index {
    visits: Arc<Visits>,
    offers:Arc<offer::Inbox>,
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
) -> Result<Option<Issuer>, HostError> {
    let remote = config.remote_dir();
    if config.private_remote_writer || !pins.bound() || !pins.current()
        || remote_state_dir(&config.home).ok().as_ref() != Some(&remote)
    {
        return Ok(None);
    }
    let directory = remote.join(DIRECTORY);
    let anchor = match open_private(&directory) {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(HostError::Revoked),
    };
    let meta = anchor.metadata().map_err(|_| unavailable())?;
    let records = harw_job_store::RecordStore::<StoredJob>::open_existing_ambient(&directory)
        .map_err(|_| unavailable())?.ok_or(HostError::Revoked)?;
    // Both opens must designate the same private directory. Compare the actual
    // store handle, never a second stat of the pathname.
    let opened = records.root_dir().try_clone().map_err(|_| unavailable())?
        .into_std_file().metadata().map_err(|_| unavailable())?;
    if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
        return Err(HostError::Revoked);
    }
    let store = Arc::new(FsJobRecordStore::from_dir(
        records.root_dir().try_clone().map_err(|_| unavailable())?,
    ).map_err(|_| unavailable())?);
    let index = Index {
        visits: Arc::new(Visits::default()),
        offers:Arc::new(offer::Inbox::default()),
        home: config.home.clone(), remote,
        profile: harw_home::active_profile_name(&config.home),
        gateway: gateway.clone(),
        gateway_key: harw_node_transport::node_key_fingerprint(public_key)
            .ok_or(HostError::Revoked)?,
        epoch: host.epoch(), pins, members, root: (meta.dev(), meta.ino()),
        records: Arc::clone(&store),
    };
    // Only the mounted directory may reconcile its interrupted claims.
    // The ordinary profile worker never opens an app record by work ID.
    let profile_dir = harw_home::profile_dir(&index.home, &index.profile)
        .map_err(|_| HostError::Revoked)?;
    // Reconciliation can expire a stale claim and change the profile
    // charge. It skips busy lane locks, unlike a new lane reservation.
    mounted_epoch(host, index.epoch, || {
        let current = open_private(&index.remote.join(DIRECTORY))
            .and_then(|dir| dir.metadata()).map_err(|_| HostError::Revoked)?;
        if !index.pins.current()
            || remote_state_dir(&index.home).ok().as_ref() != Some(&index.remote)
            || (current.dev(), current.ino()) != index.root
        {
            return Err(HostError::Revoked);
        }
        harw_job_runtime::lanes::profile::ProfileAdmission::reconcile_paired(
            &profile_dir.join("jobs"), store.records(),
        ).map_err(|_| unavailable())?;
        let issuer = Issuer(index.clone(), host.clone());
        host.install_app_jobs(Arc::new(Server { index, store }))?;
        Ok(Some(issuer))
    })
}

impl Index {
    fn live(&self, member: &VerifiedUserMembership, permit: &Permit) -> Result<(), HostError> {
        crate::personal_uia_grant::require_delegate_owner(&self.remote, member)?;
        self.live_session(member, &permit.session, permit.generation, permit.workbench_revision)
    }

    fn live_session(
        &self, member: &VerifiedUserMembership, session: &SessionId, generation: u32,
        revision: harw_types::ContentDigest,
    ) -> Result<(), HostError> {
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
        // A snapshot is a freshness fence only. Notes and hypotheses cannot
        // issue grants. The reviewed effect independently binds all inputs.
        let profile = harw_home::profile_dir(&self.home, &self.profile)
            .map_err(|_| HostError::Revoked)?;
        let knowledge = harw_knowledge::KnowledgeStore::new(&harw_home::knowledge_dir(&profile));
        let scope = harw_knowledge::workbench::WorkbenchScope::Session(
            session.as_str().to_owned(),
        );
        let snapshot = harw_knowledge::workbench::read_context_snapshot(&knowledge, &scope)
            .map_err(|_| HostError::Revoked)?;
        if snapshot.revision() != revision {
            return Err(HostError::Revoked);
        }
        let row = harw_session_host::record::RecordStore::new(&self.remote.join("host"))
            .load(session)?.ok_or(HostError::Revoked)?;
        if &row.session_id != session || row.state.is_terminal()
            || row.host_epoch != self.epoch || row.generation != generation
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
        if !allowed || !p.result || request.job() != &p.job || p.profile != self.profile
            || p.gateway != self.gateway || p.gateway_key != self.gateway_key
            || p.tenant != member.tenant || p.user != member.user_id
            || p.device != member.device || p.node != member.node
            || match p.association {
                None => p.installation_key != member.key_fingerprint,
                Some(id) => id == [0; 32] || p.installation_key == member.key_fingerprint
                    || p.installation_key == p.gateway_key,
            }
            || [p.partition, p.signer, p.installation_key, p.gateway_key].contains(&[0; 32])
            || p.membership_revision == 0 || p.resolve != (p.single_literal_slot.is_some() || p.page.is_some())
            || p.page.as_ref().is_some_and(|page| !page.valid() || p.single_literal_slot.is_some())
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
            reviewed_stage: p.reviewed_stage,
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

impl Index {
    fn check_origin(
        &self, origin: Origin<'_>, job: &ApprovedJob, request: &Request,
        association: Option<[u8; 32]>,
    ) -> Result<(), PortError> {
        // The caller still checks the durable owner permit, claim, stage
        // and receipt on settlement. No reply is sent on that path.
        let attached = self.visits.lock().map_err(|_| PortError::Revoked)?
            .get(&job.binding).cloned().ok_or(PortError::Revoked)?;
        // The retained approval is independent of transport lifetime.
        // Settlement may outlive a visit but cannot outlive revocation.
        if !attached.authority.current()
            || (matches!(origin, Origin::Remote(_) | Origin::Companion(_))
                && matches!(request, Request::Submit { .. }) && !attached.authority.first())
        {
            return Err(PortError::Revoked);
        }
        match (association, attached.companion.as_ref()) {
            (None, None) if !matches!(origin, Origin::Companion(_)) => {}
            (Some(id), Some(session)) if !matches!(origin, Origin::Remote(_))
                && session.current(id) => {}
            _ => return Err(PortError::Revoked),
        }
        if matches!(origin, Origin::Settlement(_)) { return Ok(()); }
        if attached.expires != job.expires || attached.expires <= Timestamp::now()
            || attached.visit.member() != &job.member || !attached.visit.current()
            || matches!(origin, Origin::Remote(v) | Origin::Companion(v) if !attached.visit.same_connection(v))
            || !allowed_on_visit(attached.original, request)
        {
            return Err(PortError::Revoked);
        }
        Ok(())
    }
}

impl GrantIndex for Index {
    fn browser_offer(&self,visit:&AppJobVisit,call:harw_protocol::app_adapter::page::offer_transport::OfferCall)
        ->Result<harw_protocol::app_adapter::page::offer_transport::OfferReply,HostError>{
        if !self.pins.current()||self.pins.fingerprint(visit.member().node.as_str())!=Some(visit.member().key_fingerprint){return Err(HostError::Revoked);}
        self.offers.handle(visit,call)
    }
    fn attributed(
        &self, visit: &AppJobVisit, call: &harw_protocol::app_adapter::companion::Call,
        effect: impl FnOnce(&ApprovedJob) -> Result<Reply, HostError>,
    ) -> Result<harw_protocol::app_adapter::companion::Response, HostError> {
        self.with_current(Origin::Companion(visit), call.request(), |job| {
            // The grant read lock excludes replacement while the proof is
            // consumed. Never call a verifier with the visits mutex held.
            let session = self.visits.lock().map_err(|_| HostError::Revoked)?
                .get(&job.binding).and_then(|a| a.companion.clone())
                .ok_or(HostError::Revoked)?;
            session.handle(job.binding, call, || {
                self.check_origin(Origin::Companion(visit), job, call.request(),
                    Some(session.association_id())).map_err(|_| HostError::Revoked)?;
                effect(job)
            })
        })
    }

    fn with_current<T>(
        &self,
        origin: Origin<'_>,
        request: &Request,
        effect: impl FnOnce(&ApprovedJob) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let member = match origin {
            Origin::Remote(visit) | Origin::Companion(visit) => visit.member(),
            Origin::Dispatch(member) | Origin::Settlement(member) => member,
        };
        let mut effect = Some(effect);
        let mut reply = None;
        self.members.with_endpoint_members(std::slice::from_ref(member), &mut || {
            let (_hold, bytes) = read_grant(&self.records, request.job())?;
            let (permit, job) = self.resolve(member, request, &bytes).map_err(|_| PortError::Revoked)?;
            self.live(member, &permit).map_err(|_| PortError::Revoked)?;
            self.check_origin(origin, &job, request, permit.association)?;
            reply = Some(effect.take().ok_or(PortError::Revoked)?(&job));
            self.live(member, &permit).map_err(|_| PortError::Revoked)?;
            self.check_origin(origin, &job, request, permit.association)?;
            Ok(())
        }).map_err(|_| HostError::Revoked)?;
        reply.ok_or(HostError::Revoked)?
    }
}

mod chat;

/// Held only by the local Workbench approval executor, never by a client.
pub(in crate::session_serve_remote) struct Issuer(Index, SessionHost);

// Local owner operations do not enter through SessionPort::app_call.
// Order them against both durable restart and drain, before membership,
// grant and job locks. Never enter from an already fenced RPC.
fn mounted_epoch<T>(
    host: &SessionHost,
    epoch: u64,
    effect: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    let expected = std::num::NonZeroU64::new(epoch).ok_or(HostError::Revoked)?;
    host.with_live_owner_epoch(expected, effect).ok_or(HostError::Revoked)?
}

impl Issuer {
    fn local_job<T>(
        &self,
        origin: Origin<'_>,
        request: &Request,
        effect: impl FnOnce(&ApprovedJob) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        mounted_epoch(&self.1, self.0.epoch, || self.0.with_current(origin, request, effect))
    }
}

/// Construct inside the reviewed effect with its budget reservation held.
/// The approval digest covers app identity/lineage, route, input, memory
/// choice, recipient, operation set and the scoped allocation.
pub(in crate::session_serve_remote) struct ReviewedInstallation<'a> {
    // Exact assignment supplied by the guarded local owner effect.
    pub visit: &'a AppJobVisit,
    pub stage: &'a Stage<'a>,
    pub job: WorkId,
    pub session: SessionId,
    pub generation: u32,
    pub workspace: WorkspaceId,
    pub installation_key: [u8; 32],
    pub companion: Option<Arc<companion::Enrollment>>,
    pub partition: [u8; 32],
    pub signer: [u8; 32],
    // Only supplied by the native owner's reviewed compiler projection.
    pub single_literal_slot: Option<std::num::NonZeroU64>,
    pub recipient_wrapper: &'a dyn harw_secrets::DekWrapper,
    pub workbench_revision: harw_types::ContentDigest,
    pub approval: [u8; 32],
    pub recipient: [u8; 32],
    pub expires: Timestamp,
    pub tokens: u64,
    pub result: bool,
    pub resolve: bool,
    pub pause: bool,
    pub resume: bool,
    pub cancel: bool,
}

/// Local handoff to the authenticated enrollment owner. No serialization of
/// the permit, approval, key wrapper, session content or owner allocation.
pub(in crate::session_serve_remote) struct IssuedRegistration {
    // A retry following a lost response must restore, never initialize new custody.
    pub(in crate::session_serve_remote) first_issue: bool,
    pub(in crate::session_serve_remote) association: Option<[u8; 32]>,
    pub(in crate::session_serve_remote) binding: [u8; 32],
    pub(in crate::session_serve_remote) job: WorkId,
    pub(in crate::session_serve_remote) session: SessionId,
    pub(in crate::session_serve_remote) generation: u32,
    pub(in crate::session_serve_remote) expires: Timestamp,
    pub(in crate::session_serve_remote) partition: [u8; 32],
    pub(in crate::session_serve_remote) signer: [u8; 32],
    pub(in crate::session_serve_remote) installation_key: [u8; 32],
    pub(in crate::session_serve_remote) device: DeviceId,
    pub(in crate::session_serve_remote) tenant: TenantId,
    pub(in crate::session_serve_remote) profile: String,
    pub(in crate::session_serve_remote) gateway: NodeId,
    pub(in crate::session_serve_remote) gateway_key: [u8; 32],
    pub(in crate::session_serve_remote) membership_revision: u64,
    pub(in crate::session_serve_remote) host_epoch: u64,
    pub(in crate::session_serve_remote) recipient: [u8; 32],
    pub(in crate::session_serve_remote) result: bool,
    pub(in crate::session_serve_remote) resolve: bool,
    pub(in crate::session_serve_remote) pause: bool,
    pub(in crate::session_serve_remote) resume: bool,
    pub(in crate::session_serve_remote) cancel: bool,
    pub(in crate::session_serve_remote) single_literal_slot: Option<std::num::NonZeroU64>,
    pub(in crate::session_serve_remote) page: Option<harw_protocol::app_adapter::page::PageProjection>,
}

use harw_app_adapter_worker::{Authority, ExecutionError, Stage, execution::settlement::Dispatch};

pub(in crate::session_serve_remote) mod completion;

impl Issuer {
    /// Called only by the trusted worker with the reviewed binding from
    /// issuance, never from the remote submit handler. No lock spans inference.
    fn execute_claim<A: Authority>(
        &self,
        member: &VerifiedUserMembership,
        binding: [u8; 32],
        claim: &JobClaim,
        stage: &Stage<'_>,
        owner: &mut A,
        caller: &A::Caller,
        grant: &A::Grant,
    ) -> Result<Dispatch, ExecutionError> {
        let request = Request::Submit { job: claim.job.id.clone() };
        let commitment = stage.review_commitment().map_err(|_| ExecutionError::Denied)?;
        use harw_app_adapter_worker::execution::Boundary;
        let live = |boundary| {
            let origin = match boundary {
                Boundary::Dispatch => Origin::Dispatch(member),
                Boundary::Settlement => Origin::Settlement(member),
            };
            self.local_job(origin, &request, |job| {
                if job.binding != binding || job.reviewed_stage != commitment
                    || stage.admission.ceiling.tokens != job.tokens
                {
                    return Err(HostError::Revoked);
                }
                job.check_claim(&self.0.records, claim)
            }).map_err(|_| ExecutionError::Revoked)
        };
        live(Boundary::Dispatch)?;
        Ok(stage.execute_managed(claim, owner, caller, grant, live))
    }
}

impl Issuer {
    /// Reconcile only from the owner's settled journal. The final callback
    /// rechecks the owner fence without re-entering the job or membership lock.
    fn publish_settled(
        &self,
        member: &VerifiedUserMembership,
        stage: &Stage<'_>,
        admitted: &worker::ManagedClaim,
        output: harw_app_adapter_worker::delivery::Delivery<'_>,
        key: &dyn harw_secrets::DekWrapper,
        now: u64,
        owner_current: impl FnOnce() -> Option<u64>,
    ) -> Result<(), HostError> {
        if !admitted.matches(output.binding, output.claim) {
            return Err(HostError::Revoked);
        }
        let request = Request::Result { job: output.claim.job.id.clone() };
        let claim = output.claim;
        let binding = output.binding;
        let recipient = output.recipient;
        let check = |job: &ApprovedJob| {
            if job.binding != binding || job.recipient != recipient
                || stage.admission.ceiling.tokens != job.tokens
                || stage.review_commitment().map_err(|_| HostError::Revoked)? != job.reviewed_stage
            {
                return Err(HostError::Revoked);
            }
            job.check_claim(&self.0.records, claim).map(|_| ())
        };
        self.local_job(Origin::Settlement(member), &request, &check)?;
        // Key custody can block. No epoch, membership, grant or job lock
        // spans encryption. A retired host must discard the sealed result.
        let sealed = stage.seal_delivery(output, key, now).map_err(|_| unavailable())?;
        self.local_job(Origin::Settlement(member), &request, |job| {
            check(job)?;
            sealed.commit(&self.0.records, || {
                let observed = owner_current().ok_or(harw_app_adapter_worker::MemoryError::Denied)?;
                if Timestamp::now() >= job.expires {
                    return Err(harw_app_adapter_worker::MemoryError::Denied);
                }
                Ok(observed)
            }).map_err(|_| unavailable())
        })
    }
}

impl Issuer {
    /// One already selected job from the trusted owner. The serve worker
    /// reserves its profile lane outside all membership and grant locks.
    fn claim_ready(
        &self,
        member: &VerifiedUserMembership,
        job: &WorkId,
        binding: [u8; 32],
        revision: u64,
        runner: &harw_job_runtime::RunnerId,
    ) -> Result<Option<worker::ManagedClaim>, HostError> {
        let request = Request::Submit { job: job.clone() };
        let before = self.local_job(Origin::Dispatch(member), &request, |approved| {
            worker::ready(&self.0.records, approved, binding, revision)
        })?;
        let Some(seat) = crate::job_worker::JobWorkerOptions::reserve_paired(
            &self.0.home, &self.0.profile, &self.0.records, &before, runner.as_str(),
        ).map_err(|_| unavailable())? else {
            return Ok(None);
        };
        mounted_epoch(&self.1, self.0.epoch, || {
            worker::activate(&self.0, member, &self.0.records, &before, runner, seat, binding)
        }).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_effect_rejects_replaced_and_draining_hosts()
        -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let state = root.path().join("host");
        let sessions = root.path().join("sessions");
        harw_local_host::private_dir(&state)?;
        harw_local_host::private_dir(&sessions)?;
        let stores = harw_local_host::open_durable_stores(&sessions, &state)?;
        let open = || SessionHost::open(
            harw_session_host::HostConfig::new(state.clone()),
            Arc::new(crate::session_serve_remote::tests::NoopDriver),
            stores.transcripts.clone(),
            stores.approvals.clone(),
        );
        let first = open()?;
        let epoch = first.epoch();
        let calls = std::cell::Cell::new(0);
        let effect = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        assert!(mounted_epoch(&first, 0, effect).is_err());
        mounted_epoch(&first, epoch, effect)?;
        // A replacement has advanced durable state without draining the
        // old process. Its in-memory epoch still matches the old permit.
        let second = open()?;
        assert_ne!(epoch, second.epoch());
        assert!(!first.is_draining());
        assert!(mounted_epoch(&first, epoch, effect).is_err());
        assert!(mounted_epoch(&second, epoch, effect).is_err());
        mounted_epoch(&second, second.epoch(), effect)?;
        second.drain(0);
        assert!(mounted_epoch(&second, second.epoch(), effect).is_err());
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    #[test]
    fn replacement_can_recover_or_cancel_but_cannot_requeue() {
        let id = WorkId::new();
        for request in [
            Request::Submit { job: id.clone() },
            Request::Pause { job: id.clone(), revision: 1 },
            Request::Resume { job: id.clone(), revision: 2 },
        ] {
            assert!(allowed_on_visit(true, &request));
            assert!(!allowed_on_visit(false, &request));
        }
        for request in [
            Request::Status { job: id.clone() },
            Request::Result { job: id.clone() },
            Request::Resolve { job: id.clone(), epoch: 1, digest: [7; 32] },
            Request::Cancel { job: id, revision: 3 },
        ] {
            assert!(allowed_on_visit(false, &request));
        }
    }
}
