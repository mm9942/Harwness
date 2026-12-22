//! Explicit host-wide DoD observation grant, independent of file and chat
//! rights. The protected Unix and Onion transports bind separate authorities.
use crate::ClientIdentity;
use harw_protocol::{
    PortError,
    dod::{AnswerReceipt, AnswerRequest, Snapshot, SnapshotRequest, WakeReply, WakeRequest},
};
use harw_types::{
    AuthStrength, IngressSurface, PermissionTier, PrincipalKind, TenantId, TrustZone,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Immutable startup grant. Removal requires restarting this host; device
/// revocation, pin-policy change and role demotion are checked on each read.
#[derive(PartialEq, Eq)]
pub struct DodReadGrant {
    tenant: String,
    device: String,
    peer_node: String,
    key: [u8; 32],
}

impl DodReadGrant {
    /// Exact four fields: tenant device peer-node 64 lowercase hex digits.
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > 1024 {
            return None;
        }
        let mut fields = raw.split_ascii_whitespace();
        let tenant = fields.next()?;
        let device = fields.next()?;
        let peer_node = fields.next()?;
        let hex = fields.next()?;
        if fields.next().is_some() || hex.len() != 64 {
            return None;
        }
        let valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        };
        if !valid(tenant) || !valid(device) || !valid(peer_node) {
            return None;
        }
        let mut key = [0; 32];
        for (i, pair) in hex.as_bytes().chunks_exact(2).enumerate() {
            let digit = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                _ => None,
            };
            let [high, low] = pair else {
                return None;
            };
            key[i] = digit(*high)? * 16 + digit(*low)?;
        }
        if key == [0; 32] {
            return None;
        }
        Some(Self {
            tenant: tenant.into(),
            device: device.into(),
            peer_node: peer_node.into(),
            key,
        })
    }

    /// Compare all four fields of two independently configured startup grants.
    #[must_use]
    pub fn same_scope(&self, other: &Self) -> bool {
        self == other
    }

    /// Exact tenant, device, peer node and pinned key fingerprint. Used for
    /// matching current enrolled Owner policy even without an open visit.
    #[must_use]
    pub fn scope(&self) -> (&str, &str, &str, &[u8; 32]) {
        (&self.tenant, &self.device, &self.peer_node, &self.key)
    }

    /// Compare an issued binding to this grant. A match alone supplies no
    /// evidence of current Owner status or an unrevoked membership.
    #[must_use]
    pub fn matches_member(&self, member: &crate::membership::VerifiedUserMembership) -> bool {
        self.scope()
            == (
                member.tenant.as_str(),
                member.device.as_str(),
                member.node.as_str(),
                &member.key_fingerprint,
            )
    }

    /// Stable audit identity derived from the exact grant, not user input.
    pub(crate) fn answer_actor(&self) -> String {
        let mut material = format!(
            "harw.dod.answer/v1\n{}\n{}\n{}\n",
            self.tenant, self.device, self.peer_node
        )
        .into_bytes();
        material.extend_from_slice(&self.key);
        harw_types::ContentDigest::of(&material).to_string()
    }

    pub(crate) fn admits(&self, id: &ClientIdentity) -> bool {
        id.zone == TrustZone::Remote
            && id.strength == AuthStrength::MutualTls
            && id.principal.kind() == PrincipalKind::Human
            && id.agent.is_none()
            && id.principal.tier() == PermissionTier::Owner
            && id
                .tenant
                .as_ref()
                .is_some_and(|value| value.as_str() == self.tenant)
            && id
                .device
                .as_ref()
                .is_some_and(|value| value.as_str() == self.device)
            && id
                .authenticated_node
                .as_ref()
                .is_some_and(|value| value.as_str() == self.peer_node)
            && id.authenticated_key_fingerprint == Some(self.key)
            && id.principal.id() == format!("device:{}", self.device)
    }
}

/// Read-only source installed by the application composition root. Never
/// receives a user-selected file path, shell argument or model identity.
pub type DodReadProvider =
    Arc<dyn Fn(SnapshotRequest, DodReadOptions) -> Result<Snapshot, PortError> + Send + Sync>;

/// Options bound by the authenticated connection and completed feature negotiation.
#[derive(Default)]
pub struct DodReadOptions {
    /// Present only on an independently negotiated, authenticated Owner
    /// inbox visit. The application must also check the assignment and grant.
    pub assignment_reader: Option<crate::membership::VerifiedUserMembership>,
    pub question_paging: bool,
    /// Exact actor allowed to see its receipts. `None` withholds receipts.
    pub actor: Option<String>,
}

/// Enter the still-current advisory authority for one nonblocking socket
/// poll. Implementations must not retain any policy lock across polls.
pub type DodOverviewDelivery =
    Arc<dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + Send + Sync>;

/// Run one immediate local registration change under live visit authority.
/// Prepare data before entry. Never perform network I/O in this callback.
pub type DodWakeCommit<'a> =
    dyn FnMut(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + 'a;

/// The application compares the provisioned authority before any change and
/// enters the commit gate once before returning success, including for an
/// idempotent no-op. The exact member is pinned at hello.
pub type DodWakeProvider = Arc<
    dyn Fn(
            &crate::membership::VerifiedUserMembership,
            WakeRequest,
            &mut DodWakeCommit<'_>,
        ) -> Result<WakeReply, PortError>
        + Send
        + Sync,
>;

/// Runs the local decision rename while its authority is held. Remote I/O and
/// staged-file writes precede this action. Directory sync follows the rename.
pub type DodDecisionGate =
    Arc<dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + Send + Sync>;

/// Request-scoped authority from the session host. Local owners can still
/// recheck current admission. A remote owner uses the separate decision gate
/// so authorization, revocation and carrier loss share a commit order.
#[derive(Clone)]
pub struct DodAnswerAuthority {
    current: Arc<dyn Fn() -> bool + Send + Sync>,
    gate: DodDecisionGate,
    committed: Arc<AtomicBool>,
}

impl DodAnswerAuthority {
    pub(crate) fn new(current: Arc<dyn Fn() -> bool + Send + Sync>, gate: DodDecisionGate) -> Self {
        Self {
            current,
            gate,
            committed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn decide(
        &self,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        (self.gate)(write)?;
        self.committed.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn committed(&self) -> bool {
        self.committed.load(Ordering::Acquire)
    }
}

impl std::ops::Deref for DodAnswerAuthority {
    type Target = dyn Fn() -> bool + Send + Sync;

    fn deref(&self) -> &Self::Target {
        self.current.as_ref()
    }
}

pub type DodAnswerProvider = Arc<
    dyn Fn(&str, AnswerRequest, DodAnswerAuthority) -> Result<AnswerReceipt, PortError>
        + Send
        + Sync,
>;

pub type DodAuthority = Arc<dyn Fn() -> bool + Send + Sync>;

pub type DodReceiptProvider = Arc<
    dyn Fn(&str, &AnswerRequest, DodAuthority) -> Result<Option<AnswerReceipt>, PortError>
        + Send
        + Sync,
>;

pub(crate) struct DodAnswerService {
    pub grant: DodReadGrant,
    pub answer: DodAnswerProvider,
    pub receipt: Option<DodReceiptProvider>,
}

pub(crate) struct DodReadService {
    pub grant: DodReadGrant,
    pub read: DodReadProvider,
    pub inbox_mounted: bool,
    pub answer: Option<DodAnswerService>,
}

/// Pairs of visible finding-record digests and freshly verified local
/// workload keys. Empty when a source cannot establish exact custody.
pub type WorkloadObservations = Arc<
    dyn Fn(&Snapshot) -> Vec<(harw_types::ContentDigest, harw_types::ContentDigest)> + Send + Sync,
>;

/// Independent DoD admission installed only on a protected Unix listener.
pub struct LocalDodService {
    pub(crate) application: crate::ApplicationAudit,
    pub(crate) observations: Option<WorkloadObservations>,
    uid: u32,
    principal: String,
    tenant: Option<TenantId>,
    read: DodReadProvider,
    answer: Option<DodAnswerProvider>,
}

impl std::fmt::Debug for LocalDodService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalDodService")
            .field("uid", &self.uid)
            .finish_non_exhaustive()
    }
}

impl LocalDodService {
    /// Bound to the listener's explicitly admitted kernel UID and tenant.
    #[must_use]
    pub fn new(
        uid: u32,
        tenant: Option<TenantId>,
        read: DodReadProvider,
        answer: Option<DodAnswerProvider>,
    ) -> Self {
        Self {
            uid,
            principal: format!("uid:{uid}"),
            application: crate::ApplicationAudit::new(tenant.clone()),
            observations: None,
            tenant,
            read,
            answer,
        }
    }

    /// Install only for the protected Unix read service. No network
    /// peer or wire parameter selects the evidence source.
    #[must_use]
    pub fn with_workload_observations(mut self, source: WorkloadObservations) -> Self {
        self.observations = Some(source);
        self
    }

    pub(crate) fn admits(&self, id: &ClientIdentity) -> bool {
        id.zone == TrustZone::Local
            && id.strength == AuthStrength::PeerCredential
            && id.principal.kind() == PrincipalKind::Human
            && id.principal.surface() == IngressSurface::Tui
            && id.principal.id() == self.principal
            && id.tenant == self.tenant
            && id.agent.is_none()
            && id.device.is_none()
            && id.authenticated_node.is_none()
            && id.authenticated_key_fingerprint.is_none()
    }

    fn actor(&self) -> String {
        let tenant = self.tenant.as_ref().map_or("", TenantId::as_str);
        let scope = format!("harw.dod.unix-answer/v1\n{}\n{tenant}", self.uid);
        harw_types::ContentDigest::of(scope.as_bytes()).to_string()
    }
}

pub(crate) enum AdmittedDodService<'a> {
    Onion(&'a DodReadService),
    Unix(&'a LocalDodService),
}

impl AdmittedDodService<'_> {
    pub fn read(&self) -> &DodReadProvider {
        match self {
            Self::Onion(service) => &service.read,
            Self::Unix(service) => &service.read,
        }
    }

    pub fn inbox_mounted(&self) -> bool {
        match self {
            Self::Onion(service) => service.inbox_mounted,
            Self::Unix(_) => true,
        }
    }

    pub fn answer(&self, id: &ClientIdentity) -> Option<(&DodAnswerProvider, String)> {
        match self {
            Self::Onion(service) => {
                let answer = service
                    .answer
                    .as_ref()
                    .filter(|answer| answer.grant.admits(id))?;
                Some((&answer.answer, answer.grant.answer_actor()))
            }
            Self::Unix(service) => Some((service.answer.as_ref()?, service.actor())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grant_has_exact_scope_and_nonzero_key() {
        let key = "a1".repeat(32);
        assert!(DodReadGrant::parse(&format!("tenant device node {key}")).is_some());
        assert!(DodReadGrant::parse(&format!("tenant device node {key} extra")).is_none());
        assert!(DodReadGrant::parse(&format!("tenant device node {}", "00".repeat(32))).is_none());
        assert!(DodReadGrant::parse("tenant device node bad").is_none());
    }
}
