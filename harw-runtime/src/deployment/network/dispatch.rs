//! Durable background dispatch restricted to an enrolled DualPlane root.
//! No unrelated job operations or generic restart executor are mounted here.
use std::{
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_core::ChildRecoveryView;
use harw_job_core::Budget;
use harw_protocol::internal_probe::runtime::Permit;
use harw_session_store::JobStore;
use harw_types::{
    ApprovalActor, ContentDigest, DeviceId, IngressSurface, PermissionTier, PrincipalKind,
    SessionId, TenantId, WorkspaceId,
};
use jiff::SignedDuration;
use serde::Deserialize;

use super::{Pin, now_ms, refused};
use crate::{EntryKind, RuntimeResult, RuntimeSpec};

// The launcher validates the full, closed policy. The runtime reads this
// subset independently from the exact file retained by the mounted gateway.
#[derive(Deserialize)]
struct Scope {
    version: u8,
    tenant: TenantId,
    device: DeviceId,
    root: SessionId,
    workspace: WorkspaceId,
    job_root: PathBuf,
    role: String,
    permit: Permit,
    wall_seconds: NonZeroU32,
    valid_until_ms: NonZeroU64,
}

impl Scope {
    fn budget(
        &self,
        parent: &SessionId,
        role: &str,
        actor: Option<&ApprovalActor>,
        task: &str,
    ) -> Option<Budget> {
        let Permit::StartWorker {
            task: expected,
            max_tokens,
            max_seconds,
            ..
        } = &self.permit
        else {
            return None;
        };
        let principal = ApprovalActor::Operator {
            id: format!("device:{}", self.device.as_str()),
        };
        let wall = self.wall_seconds.get();
        if self.version != 1
            || parent != &self.root
            || self.role != role
            || actor != Some(&principal)
            || task.trim().is_empty()
            || task.len() > 16 * 1024
            || task.contains('\0')
            || ContentDigest::of(task.as_bytes()) != *expected
            || wall <= max_seconds.get()
            || wall > 1800
            || now_ms()?.checked_add(u64::from(wall) * 1000)? > self.valid_until_ms.get()
        {
            return None;
        }
        Some(Budget {
            max_tokens: Some(max_tokens.get()),
            max_wall: Some(SignedDuration::from_secs(i64::from(wall))),
            max_tool_calls: Some(0),
        })
    }
}

/// A dedicated queue for one authenticated creator. No authority is
/// deserialized from a stored background job.
pub struct RemoteChildDispatch {
    pin: Pin,
    scope: Scope,
    actor: ApprovalActor,
    live: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl RemoteChildDispatch {
    /// The caller supplies the currently authenticated creator actor and
    /// a live check for that same enrollment and its publication.
    ///
    /// # Errors
    /// Refuses unpinned policy files and expired or mismatched identities.
    pub fn open(
        path: &Path,
        digest: ContentDigest,
        actor: ApprovalActor,
        live: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> RuntimeResult<Self> {
        let (pin, raw) = Pin::read(path, 8192).ok_or_else(refused)?;
        let scope: Scope = serde_json::from_slice(&raw).map_err(|_| refused())?;
        if pin.digest != Some(digest)
            || scope.version != 1
            || !live()
            || actor
                != (ApprovalActor::Operator {
                    id: format!("device:{}", scope.device.as_str()),
                })
        {
            return Err(refused());
        }
        Ok(Self {
            pin,
            scope,
            actor,
            live,
        })
    }

    pub(crate) fn check(&self, spec: &RuntimeSpec, root: Option<&SessionId>) -> RuntimeResult<()> {
        let digest = self.pin.digest.ok_or_else(refused)?;
        if spec.entry != EntryKind::SessionHost
            || spec.child_backend.is_none()
            || spec.principal.kind() != PrincipalKind::Human
            || spec.principal.surface() != IngressSurface::Gateway
            || spec.principal.tier() < PermissionTier::Operator
            || spec.principal.id() != format!("device:{}", self.scope.device.as_str())
            || root != Some(&self.scope.root)
            || !self.pin.current()
            || !(self.live)()
            || !spec
                .embedded
                .as_ref()
                .is_some_and(|agent| agent.admits_gateway_child(digest))
        {
            return Err(refused());
        }
        Ok(())
    }

    pub(crate) fn actor(&self) -> ApprovalActor {
        self.actor.clone()
    }

    pub(crate) fn queue(&self) -> (Arc<JobStore>, TenantId, WorkspaceId) {
        (
            Arc::new(JobStore::new(&self.scope.job_root.join("dispatch"))),
            self.scope.tenant.clone(),
            self.scope.workspace.clone(),
        )
    }

    pub(crate) fn admit(&self, child: &ChildRecoveryView, task: &str) -> Option<Budget> {
        if !self.pin.current() || !(self.live)() || child.child == self.scope.root {
            return None;
        }
        self.scope.budget(
            &child.parent,
            &child.role,
            child.approval_actor.as_ref(),
            task,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::internal_probe::runtime::WorkerProfile;

    #[test]
    fn exact_remote_dispatch_preserves_source_identity_purpose_and_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let scope = Scope {
            version: 1,
            tenant: TenantId::from_str("home"),
            device: DeviceId::from_str("phone"),
            root: SessionId::new(),
            workspace: WorkspaceId::from_str("work"),
            job_root: "/private".into(),
            role: "reviewer".into(),
            permit: Permit::StartWorker {
                profile: WorkerProfile::AgentPeer,
                agent: "worker@1".into(),
                task: ContentDigest::of(b"review"),
                artifact: ContentDigest::of(b"artifact"),
                max_tokens: NonZeroU64::new(40).ok_or("tokens")?,
                max_seconds: NonZeroU32::MIN,
            },
            wall_seconds: NonZeroU32::new(20).ok_or("wall")?,
            valid_until_ms: NonZeroU64::MAX,
        };
        let owner = ApprovalActor::Operator {
            id: "device:phone".into(),
        };
        let guest = ApprovalActor::Operator {
            id: "device:guest".into(),
        };
        let admit = |parent: &SessionId, role: &str, source: &ApprovalActor, task: &str| {
            scope.budget(parent, role, Some(source), task)
        };
        let budget = admit(&scope.root, "reviewer", &owner, "review").ok_or("admission")?;
        assert_eq!(budget.max_tokens, Some(40));
        assert_eq!(budget.max_tool_calls, Some(0));
        assert!(admit(&SessionId::new(), "reviewer", &owner, "review").is_none());
        assert!(admit(&scope.root, "other", &owner, "review").is_none());
        assert!(admit(&scope.root, "reviewer", &guest, "review").is_none());
        assert!(admit(&scope.root, "reviewer", &owner, "review changed").is_none());
        Ok(())
    }
}
