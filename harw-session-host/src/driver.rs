//! Port to the agent runtime (W00 §2.4 `driver.rs`).
//!
//! The host decides *when* a turn runs (arbiter, single writer); the driver
//! decides *how*: model calls, tools, transcript writes. The production
//! driver wraps `harw-core` (`run_turn_durable`, `resume_after_approval`) in
//! the gateway composition; tests use a scripted driver.
//!
//! Driver events are pushed into an [`EventSink`] that never blocks: the
//! host maps them to frames and fans them out, so a slow client can never
//! slow the turn loop (W00 D8).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use harw_protocol::{ApprovalRequest, SessionEvent, TurnEvent};
use harw_types::{ApprovalActor, PermissionTier, Principal, SessionId};

use crate::error::HostError;
use crate::identity::ConnectionId;

/// Boxed future of a driver call.
pub type DriverFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, HostError>> + Send + 'a>>;

/// Cancellation signal of one turn: flips to `true` on interrupt or drain.
pub type CancelSignal = tokio::sync::watch::Receiver<bool>;

/// What the runtime reports while it works.
#[derive(Clone, Debug)]
pub enum DriverEvent {
    /// A turn event of the root session.
    Turn(TurnEvent),
    /// A session lifecycle event.
    Session(SessionEvent),
    /// A turn event of a child agent.
    Child {
        agent: SessionId,
        parent: Option<SessionId>,
        role: String,
        event: TurnEvent,
    },
    /// State change of an agent job (a background child agent) of this
    /// session. Live-only: never written to the transcript.
    Job {
        work_id: String,
        kind: String,
        state: String,
        summary: Option<String>,
    },
    /// The turn parked on an approval.
    ApprovalRequested(ApprovalRequest),
    /// The selected prompt and its replacement committed atomically.
    HistoryReplaced,
    /// The durable transcript advanced; the host re-reads the head.
    DurableAdvanced,
}

/// Non-blocking sink for driver events of one session.
pub trait EventSink: Send + Sync {
    /// Optional observation for this precise queued input. A sink without
    /// authenticated host provenance stays silent.
    fn work_audit(&self, _input: &TurnInput) -> Option<harw_tools::executor::WorkAudit> {
        None
    }

    /// Record one event. Must not block and must not fail.
    fn emit(&self, event: DriverEvent);
}

/// One queued user submission.
#[derive(Clone, Debug)]
pub struct TurnInput {
    pub session_id: SessionId,
    pub text: String,
    /// Images attached to the prompt (base64, size-checked by the host; the
    /// driver decodes and stores them).
    pub images: Vec<harw_protocol::session_wire::SubmitImage>,
    pub files: Vec<harw_protocol::session_wire::SessionFileRef>,
    pub file_context: String,
    pub client_msg_id: String,
    /// Presence label of the submitting client (audit/log only).
    pub submitted_by: String,
    /// Host-owned origin; never deserialize this from a client.
    pub title_seed_human: bool,
    /// Host-derived actor of the submitting client.
    pub actor: ApprovalActor,
    /// Connection that submitted it (revocation drops its queued inputs).
    pub origin: ConnectionId,
    /// Item id of an earlier user message: history is cut before it and replaced before the turn runs.
    pub rewind_before: Option<String>,
    /// Host-derived canonical replacement ID; this is not sent by the client.
    pub rewrite_replacement_id: Option<harw_types::ItemId>,
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    /// The turn finished; the session is idle.
    Completed,
    /// The turn was cancelled through its [`CancelSignal`].
    Interrupted,
    /// The turn parked on an approval; the host resumes it after the
    /// approval is resolved.
    AwaitingApproval,
    /// The turn failed for an untyped reason (shown to clients as
    /// [`FailureCause::Internal`]).
    Failed(String),
    /// The turn failed for a known cause (provider auth, quota, context
    /// length, refusal, ...). Drivers should prefer this over
    /// [`Self::Failed`] so clients can show an actionable category.
    FailedWith {
        cause: FailureCause,
        /// Raw reason; the host bounds and sanitizes it before it reaches a
        /// client.
        reason: String,
    },
}

/// Why a hosted turn failed, as shown to clients.
///
/// # Failure surfacing (liveness contract)
/// A failed turn never leaves a session dead from the client's point of
/// view. The host (1) publishes one visible `SessionError` frame per failed
/// turn (`"turn failed (<label>): <bounded, sanitized message>"`) and (2)
/// returns the hosted state to `Idle` (or `Queued` when more input waits), so
/// the next submit is accepted. `HostedState::Failed` is deliberately not
/// produced: it exists on the wire for compatibility, but a state the client
/// cannot leave would contradict this contract, and the failure is already
/// reported as an event carrying its cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureCause {
    /// Provider rejected the credentials (HTTP 401/403, expired token).
    ProviderAuth,
    /// Provider quota or budget exhausted.
    Quota,
    /// The request exceeded the model's context window.
    ContextLength,
    /// The model refused the request or its output.
    Refusal,
    /// The model request failed (transport, rate limit, timeout, truncated or
    /// empty response, context assembly).
    RequestFailed,
    /// Anything else: store errors, tool or invariant failures.
    Internal,
}

impl FailureCause {
    /// Human-readable category used in the client notice.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProviderAuth => "provider authentication failed",
            Self::Quota => "provider quota or budget exhausted",
            Self::ContextLength => "context length exceeded",
            Self::Refusal => "model refused",
            Self::RequestFailed => "model request failed",
            Self::Internal => "internal error",
        }
    }
}

/// Longest message (in characters) forwarded to clients.
pub const MAX_NOTICE_CHARS: usize = 300;

/// Make an untrusted provider/error message safe to show: control characters
/// (including ANSI escape introducers) count as whitespace, whitespace runs
/// collapse to one space, and the result is cut to `max_chars` characters
/// plus an ellipsis.
#[must_use]
pub fn sanitize_notice(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if count >= max_chars {
            out.push('\u{2026}');
            return out;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }
    out
}

impl TurnOutcome {
    /// Cause and raw reason of a failed outcome; `None` for other outcomes.
    #[must_use]
    pub fn failure(&self) -> Option<(FailureCause, &str)> {
        match self {
            Self::Failed(reason) => Some((FailureCause::Internal, reason)),
            Self::FailedWith { cause, reason } => Some((*cause, reason)),
            _ => None,
        }
    }
}

/// A session setting change, applied at the turn boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setting {
    Model(String),
    Mode(String),
    Effort(String),
}

/// Trusted, host-derived execution ceiling. Never deserialized from a request or
/// restored as authority from a hosted-session record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionAdmission {
    principal: Principal,
    maximum_tier: PermissionTier,
    approval_actor: ApprovalActor,
    remote_creator: Option<(harw_types::TenantId, crate::record::CreatorExecutionBinding)>,
}

impl ExecutionAdmission {
    pub(crate) fn new(
        identity: &crate::identity::ClientIdentity,
        maximum_tier: PermissionTier,
        approval_actor: ApprovalActor,
    ) -> Self {
        Self {
            principal: identity.principal.clone(),
            maximum_tier,
            approval_actor,
            remote_creator: identity.tenant.as_ref().and_then(|tenant| {
                (identity.agent.is_none() && identity.is_remote()).then(|| {
                    (
                        tenant.clone(),
                        crate::record::CreatorExecutionBinding::from_identity(identity),
                    )
                })
            }),
        }
    }

    /// Matches the exact authenticated human creator revalidated for this
    /// execution. A legacy transcript, agent or local actor cannot stand in
    /// for the enrolled gateway device, even with the same principal label.
    #[must_use]
    pub fn admits_remote_creator(
        &self,
        tenant: &harw_types::TenantId,
        device: &harw_types::DeviceId,
        node: &harw_types::NodeId,
        fingerprint: &[u8; 32],
    ) -> bool {
        let Some((actual, binding)) = &self.remote_creator else {
            return false;
        };
        let id = format!("device:{}", device.as_str());
        actual == tenant
            && binding.kind == harw_types::PrincipalKind::Human
            && binding.surface == harw_types::IngressSurface::Gateway
            && binding.zone == harw_types::TrustZone::Remote
            && binding.strength == harw_types::AuthStrength::MutualTls
            && binding.device.as_ref() == Some(device)
            && binding.authenticated_node.as_ref() == Some(node)
            && binding.authenticated_key_fingerprint.as_ref() == Some(fingerprint)
            && self.maximum_tier >= PermissionTier::Operator
            && self.principal.tier() >= PermissionTier::Operator
            && self.principal.id() == id
            && self.approval_actor == (ApprovalActor::Operator { id })
    }

    /// Authenticated principal narrowed to the host composition's ceiling.
    #[must_use]
    pub fn principal_with_ceiling(&self, ceiling: PermissionTier) -> Principal {
        Principal::trusted_ingress(
            self.principal.kind(),
            self.principal.id(),
            self.principal.surface(),
            self.principal.tier().min(self.maximum_tier).min(ceiling),
        )
    }

    /// Current creator tier intersected with the persisted request ceiling.
    #[must_use]
    pub fn maximum_tier(&self) -> PermissionTier {
        self.maximum_tier
    }

    /// Actor from the authenticated creator connection.
    #[must_use]
    pub fn approval_actor(&self) -> &ApprovalActor {
        &self.approval_actor
    }
}

#[cfg(test)]
#[test]
fn remote_creator_requires_current_tenant_device_node_and_key() {
    use harw_types::{
        AuthStrength, DeviceId, IngressSurface, NodeId, PrincipalKind, TenantId, TrustZone,
    };
    let tenant = TenantId::from_str("tenant");
    let device = DeviceId::from_str("phone");
    let node = NodeId::from_str("client");
    let mut creator = crate::identity::test_identity::scoped(7, PermissionTier::Operator, &tenant);
    let admission = |identity: &crate::identity::ClientIdentity| {
        ExecutionAdmission::new(identity, PermissionTier::Operator, identity.actor.clone())
    };
    assert!(!admission(&creator).admits_remote_creator(&tenant, &device, &node, &[9; 32]));
    creator.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:phone",
        IngressSurface::Gateway,
        PermissionTier::Operator,
    );
    creator.actor = ApprovalActor::Operator {
        id: "device:phone".into(),
    };
    creator.device = Some(device.clone());
    creator.authenticated_node = Some(node.clone());
    creator.authenticated_key_fingerprint = Some([9; 32]);
    creator.zone = TrustZone::Remote;
    creator.strength = AuthStrength::MutualTls;
    let current = admission(&creator);
    assert!(current.admits_remote_creator(&tenant, &device, &node, &[9; 32]));
    assert!(!current.admits_remote_creator(&TenantId::new(), &device, &node, &[9; 32]));
    assert!(!current.admits_remote_creator(&tenant, &DeviceId::new(), &node, &[9; 32]));
    assert!(!current.admits_remote_creator(&tenant, &device, &NodeId::new(), &[9; 32]));
    assert!(!current.admits_remote_creator(&tenant, &device, &node, &[8; 32]));
    creator.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:phone",
        IngressSurface::Gateway,
        PermissionTier::Observer,
    );
    assert!(!admission(&creator).admits_remote_creator(&tenant, &device, &node, &[9; 32]));
}

/// Configured physical journal used by this exact driver's state store.
#[derive(Clone, Debug)]
pub struct ArchiveJournalBinding {
    pub root: std::path::PathBuf,
    pub thread: harw_types::ThreadRef,
}

/// The runtime behind the host.
pub trait TurnDriver: Send + Sync + 'static {
    /// Whether the configured writer can issue real durable checkpoints.
    fn supports_archive_checkpoints(&self) -> bool {
        false
    }

    /// Whether the driver commits an exact edit and signals the hosted replay boundary.
    fn supports_exact_rewind(&self) -> bool {
        false
    }

    /// Actual processed-writer post-sync cursor, not a replay or file head.
    fn archive_published_head(
        &self,
        _session: &SessionId,
    ) -> Result<Option<std::num::NonZeroU64>, HostError> {
        Ok(None)
    }

    /// The authoritative destination/source mapping, without opening a core or model.
    fn archive_journal_binding(
        &self,
        _session: &SessionId,
    ) -> Result<ArchiveJournalBinding, HostError> {
        Err(HostError::NotImplemented("archive journal binding"))
    }

    /// The exact content-addressed prompt media store used by this driver.
    fn archive_media_store(&self) -> Option<&harw_media::MediaStore> {
        None
    }

    /// Install freshly revalidated creator authority before building or running
    /// a core session. Drivers that execute effects must enforce this ceiling.
    fn prepare_execution(
        &self,
        _session_id: &SessionId,
        _admission: ExecutionAdmission,
    ) -> DriverFuture<'_, ()> {
        Box::pin(async {
            Err(HostError::Denied(
                "driver does not support creator execution admission".into(),
            ))
        })
    }

    /// Drop process-local state for a creation that was never published.
    /// This never deletes an established session's transcript.
    fn discard_unpublished_session(&self, _session_id: &SessionId) -> Result<(), HostError> {
        Ok(())
    }

    /// Drop cached core state of an established session so the next turn
    /// hydrates from the transcript again (head check, plan §3.5). Never
    /// deletes the transcript and leaves no admission tombstone.
    fn forget_session(&self, _session_id: &SessionId) -> Result<(), HostError> {
        Ok(())
    }

    /// Read the actual process-local writer cursor without locking the source
    /// model. `new` is the fresh session built by the same host factory.
    fn committed_fork_head(
        &self,
        _new: &SessionId,
        _source: &SessionId,
    ) -> DriverFuture<'_, Option<u64>> {
        Box::pin(async { Ok(None) })
    }

    /// Install only the host-authorized, visible prefix in a new session.
    /// Return the new transcript's post-sync sequence.
    fn seed_fork_history(
        &self,
        _new: &SessionId,
        _items: Vec<harw_protocol::items::TurnItem>,
    ) -> DriverFuture<'_, u64> {
        Box::pin(async { Err(HostError::NotImplemented("durable session fork")) })
    }

    /// Prepare durable state for a new session (transcript, meta).
    fn create_session(&self, session_id: &SessionId, title: Option<&str>) -> DriverFuture<'_, ()>;

    /// Run one user turn to completion, to an approval park, or until
    /// `cancel` flips.
    fn run_turn(
        &self,
        input: TurnInput,
        cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome>;

    /// Continue a turn that parked on an approval which is now resolved.
    fn resume_after_approval(
        &self,
        session_id: &SessionId,
        cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome>;

    /// Apply a setting before the next turn starts.
    fn apply_setting(&self, session_id: &SessionId, setting: Setting) -> DriverFuture<'_, ()>;

    /// Model name for summaries, when known.
    fn model_name(&self, session_id: &SessionId) -> Option<String>;

    /// Child agents that are currently admitted below any hosted session
    /// (global `agents.list`). Default: none known.
    fn live_agents(&self) -> Vec<LiveAgent> {
        Vec::new()
    }

    /// Requests cancellation of one child agent of `session_id`. `Ok(true)`
    /// when a running agent was signalled, `Ok(false)` when no such agent
    /// exists. Default: not supported.
    fn stop_agent(&self, _session_id: &SessionId, _agent_id: &str) -> DriverFuture<'_, bool> {
        Box::pin(async {
            Err(HostError::Denied(
                "driver does not support stopping agents".into(),
            ))
        })
    }
}

/// One admitted child agent as the driver reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAgent {
    /// Id of the child agent (its session id).
    pub agent_id: String,
    /// Hosted session whose subtree the agent belongs to.
    pub session_id: SessionId,
    /// Direct parent, when known.
    pub parent: Option<String>,
    /// Role label.
    pub role: String,
    /// Model route, when pinned.
    pub model: Option<String>,
    /// `running|waiting|done|failed`.
    pub state: String,
    /// Name of the tool in flight, when known.
    pub current_tool: Option<String>,
    /// Admission time in Unix milliseconds.
    pub started_ms: u64,
    /// Tool calls made so far.
    pub tool_calls: u32,
}
