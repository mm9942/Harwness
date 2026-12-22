//! Foreground Owner grant for a single authenticated client Session channel.
//! Request fields never select storage, a project root or row identifiers.

pub(crate) mod issue;
mod lease;
#[cfg(test)]
mod tests;

use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_protocol::{
    PortError,
    plan_status::{PlanStatusReply, PlanStatusRequest},
};
use harw_session_host::{
    ClientIdentity, SessionHost,
    host::plan_status::PlanStatusSource,
    index::ShareMode,
    membership::{UserMembershipResolver, VerifiedUserMembership as Member},
    record::HostedSessionRecord,
};
use harw_types::{ContentDigest, NodeId, PermissionTier};
use serde::Serialize;

use super::{
    PeerPolicyGate, RemoteServeConfig, dod_wake::policy::enrollment_revision, remote_state_dir,
};
use crate::{
    admin::membership::Registry, personal_uia_grant::active_device,
    personal_uia_provision::open_private, plan_status::with_selection, session_listener::SharePlan,
};

fn checked<T, E>(value: Result<T, E>) -> Result<T, PortError> {
    value.map_err(|_| PortError::Revoked)
}

fn allow(ok: bool) -> Result<(), PortError> {
    ok.then_some(()).ok_or(PortError::Revoked)
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, PortError> {
    Ok(ContentDigest::of(&checked(serde_json::to_vec(value))?))
}

#[derive(Serialize)]
struct Owner {
    node: NodeId,
    key: [u8; 32],
    profile: String,
}

fn inode(file: &File) -> Result<(u64, u64), PortError> {
    let m = checked(file.metadata())?;
    Ok((m.dev(), m.ino()))
}

impl Owner {
    fn recipient(
        &self,
        home: &Path,
        directory: &File,
        member: &Member,
        workspace: &Path,
    ) -> Result<ContentDigest, PortError> {
        let current = checked(remote_state_dir(home))?;
        allow(
            self.profile == harw_home::active_profile_name(home)
                && self.key != [0; 32]
                && member.key_fingerprint != [0; 32]
                && member.issued_revision > 0
                && inode(&checked(open_private(&current))?)? == inode(directory)?
                && checked(active_device(&current, member))?.tier == PermissionTier::Owner
                && workspace.is_absolute()
                && workspace.parent().is_some()
                && checked(workspace.canonicalize())? == workspace,
        )?;
        let project = File::from(checked(harw_fsutil::open_dir_nofollow(workspace))?);
        digest(&(
            "harw.plan-status.recipient.v1",
            self,
            inode(directory)?,
            enrollment_revision(directory)?,
            &member.user_id,
            &member.tenant,
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
            workspace,
            inode(&project)?,
        ))
    }
}

struct Source {
    owner: Owner,
    home: PathBuf,
    directory: File,
    members: Arc<Registry>,
    pins: Arc<PeerPolicyGate>,
    cwd: PathBuf,
    share: SharePlan,
}

pub(super) fn mount(
    config: &RemoteServeConfig,
    host: &SessionHost,
    members: Arc<Registry>,
    pins: Arc<PeerPolicyGate>,
    node: &NodeId,
    public_key: &[u8],
) {
    if config.private_remote_writer
        || pins.expected.is_none()
        || remote_state_dir(&config.home).ok() != Some(config.remote_dir())
    {
        return;
    }
    let Some(key) = harw_node_transport::node_key_fingerprint(public_key) else {
        return;
    };
    let Ok(directory) = open_private(&config.remote_dir()) else {
        return;
    };
    let source = Source {
        owner: Owner {
            node: node.clone(),
            key,
            profile: harw_home::active_profile_name(&config.home),
        },
        home: config.home.clone(),
        directory,
        members,
        pins,
        cwd: config.cwd.clone(),
        share: config.share.clone(),
    };
    let _ = host.install_plan_status(Arc::new(source));
}

impl Source {
    // The listener's exact transport, enrollment and publication guards are
    // already held here. Membership and the foreground lease extend through
    // the immediate send, including the second pass before serialization.
    fn with_lease(
        &self,
        identity: &ClientIdentity,
        host_epoch: u64,
        mut effect: impl FnMut(&lease::Read<'_>, &Member) -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let held = lease::Read::open(&self.directory)?;
        allow(
            identity.principal.tier() == PermissionTier::Owner
                && host_epoch == held.lease.grant.host_epoch,
        )?;
        let member = checked(self.members.resolve_current(identity))?.ok_or(PortError::Revoked)?;
        self.members
            .with_endpoint_members(std::slice::from_ref(&member), &mut || {
                self.current(&held, &member)?;
                effect(&held, &member)
            })
    }

    fn current(&self, held: &lease::Read<'_>, member: &Member) -> Result<(), PortError> {
        let grant = &held.lease.grant;
        allow(
            self.pins.current()
                && self.pins.fingerprints.get(member.node.as_str())
                    == Some(&member.key_fingerprint)
                && held.lease.recipient
                    == self.owner.recipient(
                        &self.home,
                        &self.directory,
                        member,
                        &grant.workspace,
                    )?,
        )?;
        if self.share.mode == ShareMode::Off {
            allow(checked(self.cwd.canonicalize())? == grant.workspace)?;
        } else {
            // Read only this session's server-owned sidecar. A label, a
            // generic workspace string or a fallback cwd cannot stand in.
            allow(self.share.tenant.as_ref() == Some(&member.tenant))?;
            let root = checked(crate::runtime_entry::profile_sessions_root(&self.home))?;
            let meta = checked(harw_session_store::meta::load_for_catalog(
                &root,
                &grant.session_id,
            ))?
            .ok_or(PortError::Revoked)?;
            let key = harw_home::project::project_key(&grant.workspace);
            allow(
                meta.project_root.as_ref() == Some(&grant.workspace)
                    && meta.project_key.as_ref() == Some(&key)
                    && (self.share.roots.is_empty()
                        || self.share.roots.iter().any(|root| {
                            root.canonicalize()
                                .is_ok_and(|canonical| grant.workspace.starts_with(canonical))
                        })),
            )?;
        }
        held.current()
    }
}

impl PlanStatusSource for Source {
    fn admitted(&self, identity: &ClientIdentity, host_epoch: u64) -> bool {
        self.with_lease(identity, host_epoch, |held, member| {
            let grant = &held.lease.grant;
            with_selection(
                &self.home,
                &self.owner.profile,
                &grant.workspace,
                Some(&member.tenant),
                &grant.selection,
                &grant.alias_key,
                |rows| {
                    allow(rows.digest == grant.digest)?;
                    self.current(held, member)
                },
            )
        })
        .is_ok()
    }

    fn with_status(
        &self,
        identity: &ClientIdentity,
        host_epoch: u64,
        record: &HostedSessionRecord,
        request: &PlanStatusRequest,
        attachment: &str,
        publish: &mut dyn FnMut(PlanStatusReply) -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.with_lease(identity, host_epoch, |held, member| {
            let grant = &held.lease.grant;
            allow(
                !attachment.is_empty()
                    && request.session_id == grant.session_id
                    && record.session_id == grant.session_id
                    && record.created_at == held.lease.created
                    && record.generation == held.lease.generation
                    && record.host_epoch == host_epoch
                    && record.tenant.as_ref() == Some(&member.tenant)
                    && record.fresh_human_origin
                    && record.workspace.is_none()
                    && !record.state.is_terminal()
                    && record.owner_agent.is_none()
                    && checked(
                        record.revalidate_creator_execution(identity, PermissionTier::Owner),
                    )?
                    .maximum_tier
                        == PermissionTier::Owner,
            )?;
            let binding = digest(&("harw.plan-status.remote.v1", held.revision, attachment))?;
            with_selection(
                &self.home,
                &self.owner.profile,
                &grant.workspace,
                Some(&member.tenant),
                &grant.selection,
                &grant.alias_key,
                |rows| {
                    let reply = grant.reply(request, rows, &binding.to_string())?;
                    self.current(held, member)?;
                    reply.validate_at(request, jiff::Timestamp::now())?;
                    publish(reply)
                },
            )
        })
    }
}
