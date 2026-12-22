//! `harwness-sdk` — Harwness in eigene Programme einbetten.
//!
//! # Beschreibung
//! Die SDK ist die **semver-Grenze** vor den internen `harw-*`-Crates. Ihre
//! öffentliche Fläche besteht ausschließlich aus eigenen Typen (plus
//! `serde_json::Value` für JSON-Nutzdaten); keine Signatur nennt einen
//! internen Typ. Interne Crates dürfen sich ändern, ohne dass diese Fläche
//! bricht.
//!
//! | Baustein | Zweck |
//! |---|---|
//! | [`Harwness::builder`] → [`HarwnessBuilder`] | Home, Projekt, Modell/Provider, Modus, Werkzeuge, Kontext, Freigaben |
//! | [`Harwness::session`] / [`Harwness::resume`] → [`Session`] | eine Konversation |
//! | [`Session::send`] → [`TurnReport`] | einen Turn vollständig fahren |
//! | [`Session::events`] → [`EventStream`] von [`SdkEvent`] | Live-Ereignisse (Wurzel + Kind-Agenten) |
//! | [`Session::cancel_handle`] → [`CancelHandle`] | laufenden Turn abbrechen |
//! | [`Tool`], [`FnTool`], [`ContextSource`] | eigene Werkzeuge und Kontext |
//! | [`ApprovalHandler`], [`AutoDeny`], [`approval_fn`] | Freigaben |
//! | [`SdkError`] | ein Fehlertyp für alles |
//! | `RemoteHarwness` → `RemoteSession` (Feature `remote`) | dieselbe Sitzung in einem anderen Prozess, über die Control-Plane |
//! | `ConnectionProfile` und `NodeContext` (Feature `remote`) | gepinnte Verbindungen mit eigener Schlüsselhoheit |
//! | Feature `onion` | gepinnte Verbindungen über einen gemeinsam genutzten eingebetteten Tor-Client |
//!
//! # Voraussetzungen
//! - Eine Tokio-Runtime (`rt` oder `rt-multi-thread`, mit `time`).
//! - Ein eingerichteter Root-Space (`~/.harw` bzw. `HARW_HOME`) mit aktiver
//!   UIA und — außer mit [`HarwnessBuilder::offline_echo`] — einem
//!   konfigurierten Provider. `harw` richtet beides beim ersten Start ein.
//!
//! # Beispiel
//! ```rust,no_run
//! use harwness_sdk::prelude::*;
//!
//! # async fn demo() -> Result<(), SdkError> {
//! let harwness = Harwness::builder().cwd(".").build()?;
//! let mut session = harwness.session()?;
//! let report = session.send("Welche Tests gibt es hier?").await?;
//! println!("{:?}: {}", report.status, report.text.unwrap_or_default());
//! # Ok(()) }
//! ```
//!
//! # Stabilität
//! Öffentliche Enums und Berichtstypen sind `#[non_exhaustive]`. Das Feature
//! `unstable-internals` schaltet rohe Erweiterungspunkte frei
//! (`HarwnessBuilder::raw_*`), die interne Typen nennen und **keiner**
//! semver-Zusage unterliegen.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod adapter;
mod approval;
#[cfg(feature = "onion")]
mod assistant_activity;
#[cfg(feature = "onion")]
mod assistant_artifact;
#[cfg(feature = "onion")]
mod assistant_conversation;
#[cfg(feature = "onion")]
mod assistant_cycle_start;
#[cfg(feature = "onion")]
mod assistant_history;
#[cfg(feature = "onion")]
mod assistant_presentation;
#[cfg(feature = "onion")]
mod assistant_submit_receipt;
mod builder;
#[cfg(feature = "cloud-files")]
mod cloud_files;
mod deployment;
#[cfg(feature = "onion")]
mod dod;
mod error;
mod event;
#[cfg(all(unix, feature = "fleet"))]
pub mod fleet;
mod harwness;
mod ids;
mod media;
mod session;
mod tool;
mod uia_selection;

#[cfg(feature = "agent-tools")]
mod agent_tools;
#[cfg(feature = "remote")]
mod node_credentials;
#[cfg(feature = "operator-command")]
mod operator_command;
#[cfg(feature = "remote")]
mod remote;
#[cfg(feature = "remote")]
mod remote_error;
#[cfg(feature = "remote")]
mod remote_node;
#[cfg(feature = "remote")]
mod remote_profile;
#[cfg(feature = "remote")]
mod remote_source;
#[cfg(feature = "remote-workspace")]
mod remote_workspace;
#[cfg(feature = "onion")]
mod rollover;
#[cfg(feature = "onion")]
mod rollover_error;
#[cfg(feature = "operator-command")]
pub use operator_command::{
    OperatorCommandChannel, OperatorCommandClient, OperatorCommandConnection, OperatorCommandError,
    OperatorCommandEvent, OperatorCommandIntent, OperatorCommandOutput, OperatorCommandProfile,
    OperatorCommandReceipt, OperatorCommandState, OperatorCommandStatus, operator_command_text,
};
#[cfg(feature = "terminal")]
mod terminal;

use std::future::Future;
use std::pin::Pin;

/// Ein geboxtes, `Send`-fähiges Future — Rückgabetyp der objektsicheren
/// Traits ([`Tool`], [`ContextSource`], [`ApprovalHandler`]).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub use approval::{
    AUTO_DENY_REASON, ApprovalHandler, ApprovalPolicy, ApprovalRequest, AutoDeny, Decision,
    FnApproval, approval_fn,
};
#[cfg(feature = "onion")]
pub use assistant_activity::{
    AssistantActivityReference, AssistantActivityResult, AssistantActivityState,
    AssistantActivityStatus, AssistantWorkDriverReference, AssistantWorkDriverStatus,
    MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES,
};
#[cfg(feature = "onion")]
pub use assistant_artifact::{AssistantArtifactDraft, AssistantArtifactKind};
#[cfg(feature = "onion")]
pub use assistant_conversation::{
    AssistantConversation, AssistantConversationObservation, AssistantConversationPage,
    AssistantConversationPageWithParts, AssistantSubmissionError, AssistantSubmitOutcome,
    MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};
#[cfg(feature = "onion")]
pub use assistant_cycle_start::AssistantCycleConfirmation;
#[cfg(feature = "onion")]
pub use assistant_history::{
    AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryObservation,
    AssistantHistoryPage, AssistantHistoryPageWithParts, AssistantHistoryPart,
    AssistantHistoryPartCursor, AssistantHistoryReader, AssistantHistoryRole,
    AssistantHistoryVisit, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
};
#[cfg(feature = "onion")]
pub use assistant_presentation::{AssistantPresentationClient, DodReader, EndpointVisit};
#[cfg(feature = "onion")]
pub use assistant_submit_receipt::{
    AssistantSubmitIntent, AssistantSubmitReceipt, AssistantSubmitStatus,
};
pub use builder::{DEFAULT_PRINCIPAL_ID, HarwnessBuilder, Mode, ReasoningEffort};
#[cfg(feature = "cloud-files")]
pub use cloud_files::{
    CloudDirectory, CloudFileBlock, CloudFileDownload, CloudFileEntry, CloudFileExport,
    CloudFilesClient, CloudFilesCursor, CloudFilesError, CloudFilesPage, CloudFilesVisit,
    MAX_CLOUD_FILE_BYTES,
};
pub use deployment::{DeploymentProfile, TransportProfile};
#[cfg(feature = "onion")]
pub use dod::{
    AssignedIncident, AssignmentAdvice, DodAnswerIntent, DodAssignmentOverview, DodChoice,
    DodClient, DodCoverage, DodDefenseAuditState, DodDisposition, DodError, DodFinding, DodInbox,
    DodOverviewSource, DodPageCursor, DodProbeCounters, DodQuestion, DodReceipt, DodRecovery,
    DodSensor, DodSeverityCounts, DodSnapshot, DodSourceIdentity, DodVerdict, DodWakeState,
};
pub use error::{Result, SdkError};
pub use event::{
    BackgroundResultOrigin, EventSource, EventStream, FinishStatus, PlanUpdateV1, SdkEvent,
    SessionCursorV1, ToolOutput, Usage,
};
#[cfg(feature = "onion")]
pub use harw_protocol::endpoint::{
    CaptureState, DiagnosticDomain, DiagnosticEvent, DiagnosticOperation, DiagnosticResult,
    DiagnosticStage, DiagnosticViewer, EndpointDescriptor, EndpointKind, EndpointRef,
};
#[cfg(feature = "onion")]
pub use harw_protocol::uia::{
    ASSISTANT_LEARNING_MAX_ROWS, ASSISTANT_MEMORY_BYTES, ASSISTANT_MEMORY_PAGE,
    ASSISTANT_NOTE_BYTES, ASSISTANT_OUTREACH_MAX_CONTACTS, ASSISTANT_OUTREACH_PAUSE_HOURS,
    ASSISTANT_OUTREACH_REVIEW_SECS, ASSISTANT_PLANNING_PAGE, ASSISTANT_PLANNING_REVIEW_SECS,
    ASSISTANT_PLANNING_TEXT_BYTES, ASSISTANT_REMINDER_BYTES, ASSISTANT_SCHEDULING_PAGE,
    ASSISTANT_SCHEDULING_REVIEW_SECS, ASSISTANT_WORKBENCH_PAGE, AssistantGoalRow,
    AssistantInboxReply, AssistantLearningAction, AssistantLearningField,
    AssistantLearningProposal, AssistantLearningReply, AssistantLearningRequest,
    AssistantLearningResult, AssistantLearningScope, AssistantLearningValue,
    AssistantLifecycleAction, AssistantLifecycleChange, AssistantLifecycleReply,
    AssistantLifecycleRequest, AssistantMemoryAccess, AssistantMemoryAction, AssistantMemoryReply,
    AssistantMemoryRequest, AssistantMemoryResult, AssistantMemoryRight, AssistantMemoryRow,
    AssistantMemorySource, AssistantModelChoice, AssistantNoteAuthor, AssistantNoteRow,
    AssistantNoteSuggestion, AssistantOperatorRoute, AssistantOutreachAction,
    AssistantOutreachChange, AssistantOutreachContact, AssistantOutreachReply,
    AssistantOutreachRequest, AssistantOutreachResult, AssistantPermissionsReply,
    AssistantPersonaRevisionReply, AssistantPlanRow, AssistantPlanningAction,
    AssistantPlanningChange, AssistantPlanningReply, AssistantPlanningRequest,
    AssistantPlanningResult, AssistantRouteInput, AssistantRouteStatus, AssistantScheduleChange,
    AssistantScheduleKind, AssistantScheduleRow, AssistantScheduleStatus,
    AssistantSchedulingAction, AssistantSchedulingReply, AssistantSchedulingRequest,
    AssistantSchedulingResult, AssistantSettingsReply, AssistantSetupHandoff, AssistantSetupHealth,
    AssistantSetupProposal, AssistantSetupReply, AssistantTaskRow, AssistantWorkbenchAction,
    AssistantWorkbenchReply, AssistantWorkbenchRequest, AssistantWorkbenchResult,
};
pub use harw_protocol::uia::{
    AssistantAvailability, AssistantCapability, AssistantInstanceId, AssistantInstanceKey,
    AssistantInstanceRef, AssistantOwnerWorkReference, AssistantPresentationSnapshot,
    AssistantScope, CoordinatorRef, DefinitionRef, DiscoveryCursor, DiscoveryLimit, DiscoveryPage,
    DiscoveryRequest, MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES, UiaProtocolError,
};
#[cfg(feature = "onion")]
pub use harw_protocol::uia::{
    AssistantCycleOffer, AssistantCycleStartReply, AssistantCycleStartState,
};
pub use harwness::Harwness;
pub use ids::SessionId;
pub use media::{Image, MAX_IMAGES_PER_MESSAGE};
pub use session::{
    CancelHandle, MAX_RESUMES_PER_TURN, Message, Role, Session, TurnReport, TurnStatus,
};
pub use tool::{ContextItem, ContextSource, FnTool, Tool, ToolContext, ToolError};
pub use uia_selection::{PersonalUiaRefresh, PersonalUiaSelection, PersonalUiaUpdate};

#[cfg(feature = "agent-tools")]
pub use agent_tools::{
    AgentRuntimeProof, AgentTool, AgentToolCall, AgentToolContext, AgentToolDescriptor,
    AgentToolProfile, AgentToolResult, AgentToolSession, AgentToolTarget, AgentToolTrust,
    InternalServiceSigner,
};
#[cfg(feature = "remote")]
pub use node_credentials::{NodeCredentials, NodeSigner, SigningError};
#[cfg(feature = "remote")]
pub use remote::{
    AgentGraphV1, AgentNodeV1, ObservationCursorV1, ObservationPageV1, ObservedGoalV1,
    ObservedKanbanV1, ObservedPlanV1, PlanStatusSnapshotV1, RemoteBuilder, RemoteHarwness,
    RemoteSession, RemoteSessionInfo, SessionRowV1, WorkspaceV1,
};
#[cfg(feature = "remote")]
pub use remote_error::{
    RemoteCallErrorKind, RemoteConnectError, RemoteConnectErrorKind, RemoteConnectStage,
};
#[cfg(feature = "remote")]
pub use remote_node::NodeContext;
#[cfg(feature = "remote")]
pub use remote_profile::{ConnectionProfile, OwnerStatusHubProfile, ProfileError};
#[cfg(feature = "remote")]
pub use remote_source::{RemoteSessionRef, RemoteSource};
#[cfg(feature = "remote-workspace")]
pub use remote_workspace::{
    UntrustedWorkspaceResult, WorkspaceAgentClient, WorkspaceAgentConnection, WorkspaceAgentError,
    WorkspaceAgentTarget, WorkspaceAgentTool,
};
#[cfg(feature = "onion")]
pub use rollover::{
    CheckpointOwner, LocatorAuthority, LocatorGeneration, MAX_RECOVERY_BUNDLE_BYTES,
    ManagedRolloverTarget, PinCheckpoint, PinMount, RolloverError, RolloverPhase, RolloverPlane,
    RolloverScope, RolloverStatus,
};
#[cfg(feature = "onion")]
pub use rollover_error::RolloverFailure;
#[cfg(feature = "terminal")]
pub use terminal::{
    PartialInputReceipt, TerminalClient, TerminalConnection, TerminalDisconnect, TerminalError,
    TerminalEvent, TerminalLimits, TerminalOpenIntent, TerminalOutput, TerminalProfile,
    TerminalRef, TerminalRefusal, TerminalSize, TerminalSnapshot, TerminalState,
};

/// `serde_json`, in der Fassung, die die SDK-Signaturen verwenden.
pub use serde_json;

/// Die üblichen Importe: `use harwness_sdk::prelude::*;`.
pub mod prelude {
    pub use crate::{
        ApprovalHandler, ApprovalPolicy, ApprovalRequest, AutoDeny, BoxFuture, ContextItem,
        ContextSource, Decision, EventStream, FnTool, Harwness, HarwnessBuilder, Image, Mode,
        SdkError, SdkEvent, Session, SessionId, Tool, ToolContext, ToolError, TurnReport,
        TurnStatus, approval_fn,
    };
}
