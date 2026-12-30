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
use harw_types::{ApprovalActor, ApprovalId, PermissionTier, Principal, ReviewDecision, SessionId};
use serde::{Deserialize, Serialize};

use crate::error::HostError;
use crate::host::RightGrants;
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
    /// The model call of the running turn waits for a provider rate limit.
    /// `None` = the wait is over. Live-only: never written to the transcript.
    RateLimit { retry_after_ms: Option<u64> },
    /// The turn parked on an approval.
    ApprovalRequested(ApprovalRequest),
    /// A child agent waits for an approval; the root turn does not park. The
    /// waiter is registered, and the durable approval row is issued and marked
    /// as a hosted-turn row, before this is emitted.
    ChildApprovalRequested(ApprovalRequest),
    /// The child agent no longer waits for this approval: it timed out there,
    /// ended or was stopped. Also allowed after an answer, then without effect.
    ChildApprovalClosed { request: ApprovalId },
    /// Results of finished child agents wait for the root. The host starts a
    /// background turn once the session is idle.
    BackgroundResultsReady,
    /// The selected prompt and its replacement committed atomically.
    HistoryReplaced,
    /// The durable transcript advanced; the host re-reads the head.
    DurableAdvanced,
}

/// Non-blocking sink for driver events of one session.
pub trait EventSink: Send + Sync {
    /// Available only on a live authenticated creator attachment.
    fn work_origin(&self, _input: &TurnInput) -> Option<crate::host::HostedWorkOrigin> {
        None
    }

    /// Optional observation for this precise queued input. A sink without
    /// authenticated host provenance stays silent.
    fn work_audit(&self, _input: &TurnInput) -> Option<harw_tools::executor::WorkAudit> {
        None
    }

    /// The model call of the running turn starts now. Must not block. `None`
    /// means that the kind of provider is not known. No name, address or
    /// account is passed.
    fn provider_requested(&self, _class: Option<harw_protocol::endpoint::ProviderClass>) {}

    /// Record one event. Must not block and must not fail.
    fn emit(&self, event: DriverEvent);
}

/// One queued user submission.
#[derive(Clone, Debug)]
pub struct TurnInput {
    pub session_id: SessionId,
    pub text: String,
    /// Images attached to the prompt. The host checked and stored them in the
    /// driver's media store before it accepted the submission.
    pub images: Vec<harw_protocol::MediaRef>,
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
/// turn (`"turn failed (<label>): <bounded, sanitized message>"`), followed
/// by exactly one terminal turn event when the turn had opened, and (2)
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

/// Longest message (in characters) forwarded to clients. Provider diagnostics
/// are bounded to 512 characters, so they arrive complete with their prefix.
pub const MAX_NOTICE_CHARS: usize = 700;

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
    /// The complete limits the user wants for the session, not a change: the
    /// default value removes every user limit.
    Limits(SessionLimits),
}

/// Fewest model rounds a user may allow per turn.
pub const MIN_TURN_ROUNDS: u32 = 1;
/// Fewest new tokens a user may allow per turn.
pub const MIN_TURN_TOKENS: u64 = 10_000;
/// Fewest minutes a user may allow per turn.
pub const MIN_TURN_MINUTES: u32 = 1;
/// Fewest new tokens a user may allow all child agents of a turn together.
pub const MIN_AGENTS_TOKENS: u64 = 10_000;
/// Most new tokens a user may allow all child agents of a turn together.
pub const MAX_AGENTS_TOKENS: u64 = 100_000_000;
/// Earliest compaction threshold in percent of the context window.
pub const MIN_COMPACT_PERCENT: u8 = 30;
/// Latest compaction threshold in percent of the context window.
pub const MAX_COMPACT_PERCENT: u8 = 70;

/// Limits a user chose for one session. `None` = the host's default. They only
/// narrow what the host allows; the ceilings live in the driver.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionLimits {
    /// Model rounds per turn.
    pub turn_rounds: Option<u32>,
    /// New input plus output tokens per turn.
    pub turn_tokens: Option<u64>,
    /// Wall-clock minutes per turn.
    pub turn_minutes: Option<u32>,
    /// New tokens of all child agents of one turn together.
    pub agents_tokens: Option<u64>,
    /// Compaction threshold in percent of the context window.
    pub compact_percent: Option<u8>,
}

impl SessionLimits {
    /// Check the fixed bounds that hold on every host.
    ///
    /// # Errors
    /// A display text naming the first bad key and its allowed range.
    pub fn check(&self) -> Result<(), String> {
        let bad = [
            (
                "rounds",
                self.turn_rounds
                    .is_some_and(|value| value < MIN_TURN_ROUNDS),
            ),
            (
                "tokens",
                self.turn_tokens
                    .is_some_and(|value| value < MIN_TURN_TOKENS),
            ),
            (
                "minutes",
                self.turn_minutes
                    .is_some_and(|value| value < MIN_TURN_MINUTES),
            ),
            (
                "agents",
                self.agents_tokens
                    .is_some_and(|value| !(MIN_AGENTS_TOKENS..=MAX_AGENTS_TOKENS).contains(&value)),
            ),
            (
                "compact",
                self.compact_percent.is_some_and(|value| {
                    !(MIN_COMPACT_PERCENT..=MAX_COMPACT_PERCENT).contains(&value)
                }),
            ),
        ]
        .into_iter()
        .find(|(_, bad)| *bad);
        match bad {
            Some((key, _)) => Err(allowed_range(key)),
            None => Ok(()),
        }
    }
}

/// Display text of the fixed bounds of one `/budget` key.
pub(crate) fn allowed_range(key: &str) -> String {
    match key {
        "rounds" => format!("rounds: mindestens {MIN_TURN_ROUNDS}"),
        "tokens" => format!("tokens: mindestens {MIN_TURN_TOKENS}"),
        "minutes" => format!("minutes: mindestens {MIN_TURN_MINUTES}"),
        "agents" => format!("agents: erlaubt sind {MIN_AGENTS_TOKENS} bis {MAX_AGENTS_TOKENS}"),
        _ => format!("compact: erlaubt sind {MIN_COMPACT_PERCENT} bis {MAX_COMPACT_PERCENT}"),
    }
}

/// Change of one limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitChange<T> {
    /// Leave the stored value.
    Keep,
    /// Back to the host's default.
    Default,
    /// Use this value.
    Set(T),
}

// Written out so that it holds for every `T`.
#[allow(clippy::derivable_impls)]
impl<T> Default for LimitChange<T> {
    fn default() -> Self {
        Self::Keep
    }
}

impl<T: Copy> LimitChange<T> {
    fn apply(self, stored: Option<T>) -> Option<T> {
        match self {
            Self::Keep => stored,
            Self::Default => None,
            Self::Set(value) => Some(value),
        }
    }
}

/// Per-field change of [`SessionLimits`]; the default changes nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionLimitsPatch {
    pub turn_rounds: LimitChange<u32>,
    pub turn_tokens: LimitChange<u64>,
    pub turn_minutes: LimitChange<u32>,
    pub agents_tokens: LimitChange<u64>,
    pub compact_percent: LimitChange<u8>,
}

impl SessionLimitsPatch {
    /// `stored` with the changes of this patch.
    #[must_use]
    pub fn apply(&self, stored: SessionLimits) -> SessionLimits {
        SessionLimits {
            turn_rounds: self.turn_rounds.apply(stored.turn_rounds),
            turn_tokens: self.turn_tokens.apply(stored.turn_tokens),
            turn_minutes: self.turn_minutes.apply(stored.turn_minutes),
            agents_tokens: self.agents_tokens.apply(stored.agents_tokens),
            compact_percent: self.compact_percent.apply(stored.compact_percent),
        }
    }
}

/// Token counts of the last compaction of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastCompaction {
    pub tokens_before: u64,
    pub tokens_after: u64,
    /// A model wrote a summary; otherwise old results were only trimmed.
    pub summarized: bool,
}

/// What a driver knows about the limits of a loaded session. `None` = unknown,
/// never zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionLimitsView {
    /// Context window of the active model.
    pub window_tokens: Option<u64>,
    /// Threshold at which compaction starts, with the user's percentage.
    pub threshold_tokens: Option<u64>,
    /// The same threshold without the user's percentage.
    pub default_threshold_tokens: Option<u64>,
    /// Tokens kept free for the answer.
    pub reserve_tokens: Option<u64>,
    /// Host ceilings per turn. `None` in a view means the host sets none.
    pub ceiling_rounds: Option<u32>,
    /// Counts output only, unlike [`SessionLimits::turn_tokens`].
    pub ceiling_tokens: Option<u64>,
    pub ceiling_minutes: Option<u32>,
    /// Usage of the running or last turn; `None` before the first one.
    pub used_rounds: Option<u32>,
    /// New input plus output tokens.
    pub used_tokens: Option<u64>,
    pub used_seconds: Option<u64>,
    /// New tokens of the child agents of that turn.
    pub used_agents_tokens: Option<u64>,
    /// Last compaction in this process.
    pub last_compaction: Option<LastCompaction>,
    /// The session can start child agents.
    pub delegation: Option<bool>,
}

/// How a manual compaction ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionEnd {
    /// The history was replaced and saved.
    Applied {
        tokens_before: u64,
        tokens_after: u64,
        summarized: bool,
    },
    /// The history is already small enough; nothing changed.
    Nothing,
    /// Stopped through the [`CancelSignal`]; nothing changed.
    Cancelled,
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

    /// Compact the history of an idle session now. This is no turn: it adds
    /// no message and never parks. The host runs no turn meanwhile.
    fn compact_session(
        &self,
        _session_id: &SessionId,
        _cancel: CancelSignal,
        _sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, CompactionEnd> {
        Box::pin(async { Err(HostError::NotImplemented("session compaction")) })
    }

    /// Limits, ceilings and usage of a session. Never waits for a running turn
    /// and never loads a session: `Ok(None)` = nothing loaded yet.
    fn session_limits(
        &self,
        _session_id: &SessionId,
    ) -> Result<Option<SessionLimitsView>, HostError> {
        Err(HostError::NotImplemented("session limits"))
    }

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

    /// Temporary rights and open right requests below a session, for display.
    /// Never waits for a running turn and never loads a session: `Ok(None)` =
    /// not loaded, which is not the same as none. Default: not supported.
    fn right_grants(&self, _session_id: &SessionId) -> Result<Option<RightGrants>, HostError> {
        Err(HostError::NotImplemented("temporary rights"))
    }

    /// Takes a temporary right of this session back or refuses an open request.
    /// `Ok(Some(n))` = ended, `n` workers cancelled; `Ok(None)` = no such right
    /// or request here, the same for a foreign, an ended and an unknown id. Only
    /// narrows. Never called under the slot lock: cancelled workers may report
    /// through a sink that takes it. Default: not supported.
    fn revoke_right_grant(
        &self,
        _session_id: &SessionId,
        _right: &str,
        _note: Option<&str>,
    ) -> Result<Option<usize>, HostError> {
        Err(HostError::NotImplemented("temporary rights"))
    }

    // The synchronous methods below may be called under the session's slot
    // lock and must never call an event sink. Lock order: the slot, then the
    // driver's table of child agents.

    /// Whether [`Self::select_agent`] can start sessions with a definition.
    fn supports_agent_selection(&self) -> bool {
        false
    }

    /// Use this agent definition for the session from the next turn on, `None`
    /// for the host default. The same value has no effect: this is called again
    /// before every turn, compaction and approval resume. It also works before
    /// the session's core exists, and never changes the execution admission.
    ///
    /// # Errors
    /// Refuses a change that is not possible now; the earlier choice stays.
    fn select_agent(&self, _session_id: &SessionId, agent: Option<&str>) -> Result<(), HostError> {
        match agent {
            None => Ok(()),
            Some(_) => Err(HostError::NotImplemented("agent selection")),
        }
    }

    /// Continue the session with the results of finished child agents, without
    /// a user message. Ends like [`Self::run_turn`]. `Completed` without any
    /// event when nothing is waiting any more.
    fn run_background_turn(
        &self,
        _session_id: &SessionId,
        _cancel: CancelSignal,
        _sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }

    /// Results of finished child agents that no turn has delivered yet.
    fn has_background_results(&self, _session_id: &SessionId) -> bool {
        false
    }

    /// Whether child agents of the session still run.
    fn has_running_agents(&self, _session_id: &SessionId) -> bool {
        false
    }

    /// The transcript head up to which everything from `seen` on was written
    /// by this process as mere bookkeeping, so the open core is still current.
    /// `None` when that is not certain; the host then drops the core. Must not
    /// wait for a turn.
    fn own_head_since(
        &self,
        _session_id: &SessionId,
        _seen: u64,
    ) -> Result<Option<u64>, HostError> {
        Ok(None)
    }

    /// Sessions whose earlier child agents may still have a result for them,
    /// asked once after a restart. A session need not have a hosted record.
    fn sessions_with_handoffs(&self) -> DriverFuture<'_, Vec<SessionId>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Open the session's core without a turn, so that waiting results of its
    /// child agents are reported to `sink`.
    fn watch_handoffs(
        &self,
        _session_id: &SessionId,
        _sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Request cancellation of every child agent of the session, also of
    /// nested ones; returns how many were signalled.
    fn stop_all_agents(&self, _session_id: &SessionId) -> usize {
        0
    }

    /// Whether a live child agent of the session waits for exactly this request.
    fn child_approval_waiting(&self, _session_id: &SessionId, _request: &ApprovalId) -> bool {
        false
    }

    /// Hand the recorded decision to the waiting child agent, at most once.
    /// `false`: it no longer waits, nothing runs.
    fn resolve_child_approval(
        &self,
        _session_id: &SessionId,
        _request: &ApprovalId,
        _decision: ReviewDecision,
        _reason: Option<&str>,
    ) -> bool {
        false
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
    /// Tokens used so far, when known.
    pub tokens: Option<u64>,
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn a_patch_keeps_sets_and_removes_each_field() {
        let stored = SessionLimits {
            turn_rounds: Some(5),
            turn_tokens: Some(20_000),
            ..SessionLimits::default()
        };
        assert_eq!(SessionLimitsPatch::default().apply(stored), stored);
        let patch = SessionLimitsPatch {
            turn_rounds: LimitChange::Default,
            compact_percent: LimitChange::Set(40),
            ..SessionLimitsPatch::default()
        };
        assert_eq!(
            patch.apply(stored),
            SessionLimits {
                turn_tokens: Some(20_000),
                compact_percent: Some(40),
                ..SessionLimits::default()
            }
        );
    }

    #[test]
    fn fixed_bounds_name_the_key() {
        assert_eq!(SessionLimits::default().check(), Ok(()));
        let edge = SessionLimits {
            turn_rounds: Some(MIN_TURN_ROUNDS),
            turn_tokens: Some(MIN_TURN_TOKENS),
            turn_minutes: Some(MIN_TURN_MINUTES),
            agents_tokens: Some(MAX_AGENTS_TOKENS),
            compact_percent: Some(MAX_COMPACT_PERCENT),
        };
        assert_eq!(edge.check(), Ok(()));
        for (key, bad) in [
            (
                "rounds",
                SessionLimits {
                    turn_rounds: Some(0),
                    ..edge
                },
            ),
            (
                "tokens",
                SessionLimits {
                    turn_tokens: Some(9_999),
                    ..edge
                },
            ),
            (
                "minutes",
                SessionLimits {
                    turn_minutes: Some(0),
                    ..edge
                },
            ),
            (
                "agents",
                SessionLimits {
                    agents_tokens: Some(MAX_AGENTS_TOKENS + 1),
                    ..edge
                },
            ),
            (
                "compact",
                SessionLimits {
                    compact_percent: Some(29),
                    ..edge
                },
            ),
        ] {
            assert!(bad.check().is_err_and(|text| text.starts_with(key)));
        }
    }
}
