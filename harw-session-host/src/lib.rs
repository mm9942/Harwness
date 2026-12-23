//! `harw-session-host`: the persistent session control plane host (W00 §2.4,
//! PL-65 §2).
//!
//! The host is the **single writer** of hosted sessions. Clients (local TUI,
//! phone, laptop) attach through a transport and send intentions; the host
//! admits every call against the caller's tenant and capabilities, runs at
//! most one turn per session, and fans frames out to every attachment
//! without ever blocking the turn loop.
//!
//! Transport independent: [`SessionHost::connect`] returns a
//! [`harw_protocol::SessionPort`] bound to one authenticated
//! [`ClientIdentity`]. The WebSocket layer (`harw-session-ws`) drives that
//! port; tests drive it in process.
//!
//! Module map:
//! - [`identity`]: who is calling and what they may do (never from payloads).
//! - [`index`]: profile index rows and share settings for hosted sessions.
//! - [`record`]: durable `HostedSessionRecord` files.
//! - [`replay`]: transcript records → durable frames.
//! - [`stepup`]: step-up for remote global writes (nonce, hash, expiry, audit).
//! - [`ops`]: operations backend of the minor-4 `manage`/`stepup` methods (OpsPort).
//! - [`overview`]: backend of the global `jobs.*`/`agents.*` views (feature `overview`).
//! - [`live_ring`]: bounded live buffer of the running turn.
//! - [`fanout`]: per-attachment bounded queues with coalescing and `Lagged`.
//! - [`arbiter`]: per-session FIFO, compare-and-swap on the head, idempotency.
//! - [`approvals`]: first-writer-wins approval resolution.
//! - [`driver`]: the port to the agent runtime that actually runs turns.
//! - [`durable_approvals`], [`durable_replay`]: durable adapters over
//!   `harw-session-store` for the approval and transcript ports (S04).
//! - [`agents`]: R18 agent principal registry (credential → principal,
//!   delegation, grant/narrow cascade, revocation).
//! - [`tool_host`]: R18 gateway tool host (tool registry, gateway sandbox,
//!   admission steps 8-9, in-flight calls, tool approvals).
//! - [`host`]: the composition of all of the above; `HostConnection` also
//!   implements [`harw_protocol::ToolPort`] and [`harw_protocol::GatewayPort`].

#![forbid(unsafe_code)]

pub mod agents;
mod application_audit;
pub use application_audit::ApplicationAudit;
pub mod approvals;
pub mod arbiter;
#[allow(
    dead_code,
    reason = "archive admission and transport are not exposed in this isolated foundation"
)]
pub(crate) mod archived_fork;
pub mod cloud_assistant;
mod cloud_library;
pub mod dod_read;
pub mod driver;
pub mod durable_approvals;
pub mod durable_replay;
pub mod error;
pub mod fanout;
pub mod host;
pub mod identity;
pub mod index;
pub mod listeners;
pub mod live_ring;
pub mod membership;
pub mod ops;
pub mod overview;
pub mod owner_creation;
pub mod owner_readiness_contract;
pub mod record;
pub mod remote_agents;
pub mod replay;
pub mod stepup;
pub mod tool_host;
#[cfg(unix)]
pub mod uia_catalog;
pub mod uia_grants;

pub use agents::{AgentCredential, AgentRegistry, Delegation, ResolvedAgent};
pub use durable_approvals::DurableApprovals;
pub use durable_replay::DurableTranscripts;
pub use error::HostError;
pub use host::device_access;
pub use host::{
    AssistantAdmission, AssistantDeliveryGuard, AssistantDeliveryScope, AssistantDeviceGrant,
    AssistantGrantAuthority, AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryPage,
    AssistantHistoryPartCursor, AssistantHistoryPartPage, AssistantHistoryRequest,
    AssistantHistoryRole, AssistantInboxDeliveryGuard, AssistantInteractionCheck,
    AssistantInteractionHorizon, AssistantInteractionReceipt, AssistantJobStatusProvider,
    AssistantLearningProvider, AssistantMemoryProvider, AssistantNotebookDeliveryGuard,
    AssistantNotebookWitness, AssistantOutreachProvider, AssistantPlanningProvider,
    AssistantPresentationProvider, AssistantSchedulingProvider, AssistantSendGate,
    AssistantSetupProjection, AssistantSetupProvider, AssistantSetupStepsSource,
    AssistantSubmitHorizon, AssistantSubmitStatus, AssistantTrust, AssistantTurnTarget,
    AssistantTurnWriter, AssistantWorkDriverOrigin, AssistantWorkDriverStatusProvider,
    AssistantWorkbenchProjection, AssistantWorkbenchProvider, ClaimedOwnerObservation,
    CompletedPersonalUiaReceipt, CurrentOwnerPlacement, DirectOwnerPlacementAuthority,
    FleetTurnAdmission, FleetTurnAuthority, FleetTurnCompletion, FleetTurnCurrent, FleetTurnOwner,
    HostConfig, HostConnection, MAX_ASSISTANT_HISTORY_MESSAGES, ManagedOwnerStatusPublication,
    OwnerObservationScope, OwnerObservationStatus, OwnerProcessPin, PersonalUiaReceiptRequest,
    SessionHost, canonical_persistent_uia_user_message_id, read_persistent_uia_completed_receipt,
};
pub use host::{
    AssistantApprovalsProvider, AssistantAutomationProvider, AssistantCapabilitiesProvider,
    AssistantChatSettingsProvider, AssistantContactProvider, AssistantCooperationProvider,
    AssistantDefenseProvider, AssistantDevicesProvider, AssistantIntentsProvider,
    AssistantLearningControlProvider, AssistantNotebook2Provider, AssistantNoticesProvider,
    AssistantPersonaEditorProvider, AssistantPolicyProvider, AssistantProjectProvider,
    AssistantProvisioningProvider, AssistantResultDecisionProvider,
    AssistantSessionControlProvider, AssistantThreadsProvider, AssistantTopicsProvider,
    AssistantWatchesProvider, AssistantWorkControlProvider, AssistantWorkListProvider,
    PersistentUiaReviewTargets,
};
pub use host::{
    AssistantAttachmentCapabilityProvider, AssistantAttachmentPutProvider,
    AssistantAttachmentReadProvider, AssistantAttachmentRefused, AssistantAttachmentStore,
    AssistantAttachmentVault, AssistantConversationVisit, AssistantDocumentText,
    AssistantHistoryV2Details, AssistantHistoryV2Provider, AssistantHistoryV2Query,
    AssistantHistoryV2Read, AssistantStoredFiles, AssistantSubmitV2Provider, AssistantTurnFiles,
    AssistantTurnLiveProvider,
};
pub use identity::{
    AgentPrincipal, ClientIdentity, ConnectionId, ToolGrant, ToolGrantError, caps_for_tier,
    gateway_caps_for_tier,
};
pub use index::{ProfileIndex, ProfileRow, ProfileShare, ShareMode, ShareSettings};
pub use listeners::{LOCAL_OWNER_DEVICE_PREFIX, LocalOwnerAuthority, LocalOwnerProof};
pub use ops::{OpsCaller, OpsPort, OpsRun, OpsSession, SessionAction, tier_for_caps};
pub use record::CreateOutcome;
#[cfg(feature = "read-only-workspace-tools")]
pub use tool_host::ReadOnlyWorkspaceToolScope;
pub use tool_host::{
    GatewaySandbox, NoGatewaySandbox, SessionScope, ToolApprovalIssuer, ToolHost, ToolHostBuilder,
    ToolRegistration, WorkspaceGatewaySandbox, WorkspaceSandboxConfig,
};
