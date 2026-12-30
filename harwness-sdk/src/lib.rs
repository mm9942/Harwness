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
mod assistant_live;
#[cfg(feature = "onion")]
mod assistant_presentation;
#[cfg(feature = "onion")]
mod assistant_recall;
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
    OperatorCommandEvent, OperatorCommandExpressionProfile, OperatorCommandIntent,
    OperatorCommandOutput, OperatorCommandProfile, OperatorCommandReceipt, OperatorCommandState,
    OperatorCommandStatus, operator_command_text,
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
    AssistantConversationPageWithParts, AssistantConversationV2, AssistantConversationV2Page,
    AssistantHistoryV2Cursor, AssistantHistoryV2Part, AssistantHistoryV2PartCursor,
    AssistantSubmissionError, AssistantSubmitOutcome, AssistantSubmitStop, AssistantSubmitV2Intent,
    AssistantTurnOptions, MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};
#[cfg(feature = "onion")]
pub use assistant_cycle_start::AssistantCycleConfirmation;
#[cfg(feature = "onion")]
pub use assistant_history::{
    AssistantFiles, AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryObservation,
    AssistantHistoryPage, AssistantHistoryPageWithParts, AssistantHistoryPart,
    AssistantHistoryPartCursor, AssistantHistoryReader, AssistantHistoryRole,
    AssistantHistoryVisit, AssistantRecordedFile, AssistantUpload, AssistantUploadFile,
    AssistantUploadStep, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
};
#[cfg(feature = "onion")]
pub use assistant_live::{
    AssistantLiveCursor, AssistantLiveEnd, AssistantLiveEvent, AssistantLiveFrame,
    AssistantLiveProgress, AssistantLiveQueue, AssistantQueuedMessage, AssistantStopOutcome,
    AssistantWithdrawOutcome, LiveTurn,
};
#[cfg(feature = "onion")]
pub use assistant_presentation::{
    AssistantCooperationView, AssistantPresentationClient, ComparedEvent, Comparison, DodReader,
    EndpointListing, EndpointVisit, Finding, RECOVERY_STILL_MS, RecoveryAction, RecoveryApproval,
    RecoveryImpact, RecoveryProposal, RecoveryTarget, RecoveryVerification, ResultComparison,
    STILL_MS, SourceState, SourceView, merge_sources, propose_recovery, verify_recovery,
};
#[cfg(feature = "onion")]
pub use assistant_recall::{
    AssistantRecallError, AssistantRecallPrefix, AssistantRecallSelection,
    MAX_ASSISTANT_RECALL_FACTS,
};
#[cfg(feature = "onion")]
pub use assistant_submit_receipt::{
    AssistantSubmitIntent, AssistantSubmitReceipt, AssistantSubmitStatus,
};
pub use builder::{DEFAULT_PRINCIPAL_ID, EmbeddedIngress, HarwnessBuilder, Mode, ReasoningEffort};
#[cfg(all(unix, feature = "cloud-files"))]
#[doc(hidden)]
pub use cloud_files::SealedFilesRetire;
#[cfg(feature = "cloud-files")]
pub use cloud_files::{
    CloudDirectory, CloudFileBlock, CloudFileDownload, CloudFileEntry, CloudFileExport,
    CloudFilesClient, CloudFilesCursor, CloudFilesError, CloudFilesPage, CloudFilesVisit,
    MAX_CLOUD_FILE_BYTES,
};
#[cfg(all(unix, feature = "cloud-files"))]
pub use cloud_files::{SealedFilesHome, SealedFilesVisit};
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
    CapturePurpose, CaptureState, DiagnosticDestination, DiagnosticDomain, DiagnosticEvent,
    DiagnosticOperation, DiagnosticResult, DiagnosticRights, DiagnosticSensitivity,
    DiagnosticStage, DiagnosticViewer, EndpointDescriptor, EndpointDescriptorV2, EndpointFeature,
    EndpointKind, EndpointPresence, EndpointRef, GrantTerms, WaitReason,
};
#[cfg(feature = "onion")]
pub use harw_protocol::uia::{
    ASSISTANT_APPROVAL_NOTE_BYTES, ASSISTANT_APPROVAL_QUESTION_BYTES,
    ASSISTANT_APPROVAL_SCOPE_BYTES, ASSISTANT_APPROVALS_PAGE, ASSISTANT_APPROVALS_PAGE_TEXT_BYTES,
    ASSISTANT_AUTOMATION_PAGE, ASSISTANT_CAPABILITIES_PAGE, ASSISTANT_CONTACT_MAX_HOURS,
    ASSISTANT_CONTACT_MIN_HOURS, ASSISTANT_CONTACT_OFFERS, ASSISTANT_CONTACT_TOPICS,
    ASSISTANT_DECISION_HISTORY, ASSISTANT_DECISION_NOTE_BYTES, ASSISTANT_DEFENSE_ASSIGNMENTS,
    ASSISTANT_DEFENSE_CHECK_SOURCES, ASSISTANT_DEFENSE_HOURS, ASSISTANT_DEFENSE_SCOPE_ROWS,
    ASSISTANT_DEFENSE_WORDING_BYTES, ASSISTANT_DEFINITIONS_PAGE, ASSISTANT_DEVICES_PAGE,
    ASSISTANT_DOMAIN_REVIEW_SECS, ASSISTANT_GOAL_CRITERIA, ASSISTANT_GOAL_DEPENDENCIES,
    ASSISTANT_INTENT_TEXT_BYTES, ASSISTANT_INTENTS_PAGE, ASSISTANT_JITTER_SECS,
    ASSISTANT_LEARNING_ACTIVITY_PAGE, ASSISTANT_LEARNING_MAX_ROWS, ASSISTANT_LEARNING_MAX_SLOTS,
    ASSISTANT_LEARNING_NOTE_MODE_DAYS, ASSISTANT_MAX_WATCHES, ASSISTANT_MEMORY_BYTES,
    ASSISTANT_MEMORY_CANDIDATE_PAGE, ASSISTANT_MEMORY_CANDIDATE_RECEIPTS,
    ASSISTANT_MEMORY_CANDIDATES, ASSISTANT_MEMORY_PAGE, ASSISTANT_MEMORY_RELEASE_SECONDS,
    ASSISTANT_NOTE_BYTES, ASSISTANT_NOTE_CHECKLIST, ASSISTANT_NOTE_LINKS, ASSISTANT_NOTE_RELATIONS,
    ASSISTANT_NOTE_SCHEDULES, ASSISTANT_NOTE_TAGS, ASSISTANT_NOTEBOOK2_PAGE,
    ASSISTANT_NOTICE_TEXT_BYTES, ASSISTANT_NOTICES_PAGE, ASSISTANT_NOTICES_PAGE_TEXT_BYTES,
    ASSISTANT_OCCURRENCE_PREVIEW, ASSISTANT_OUTREACH_MAX_CONTACTS, ASSISTANT_OUTREACH_PAUSE_HOURS,
    ASSISTANT_OUTREACH_REVIEW_SECS, ASSISTANT_PERSONA_DOCUMENT_BYTES,
    ASSISTANT_PERSONA_HISTORY_PAGE, ASSISTANT_PERSONA_UNMAPPED_BYTES, ASSISTANT_PLANNING_PAGE,
    ASSISTANT_PLANNING_REVIEW_SECS, ASSISTANT_PLANNING_TEXT_BYTES, ASSISTANT_REMINDER_BYTES,
    ASSISTANT_RETIREMENT_WORK, ASSISTANT_REVIEW_SECS, ASSISTANT_RUNS_PAGE,
    ASSISTANT_SCHEDULING_PAGE, ASSISTANT_SCHEDULING_REVIEW_SECS, ASSISTANT_SESSION_CONTROL_HOURS,
    ASSISTANT_SESSION_MESSAGES_PAGE, ASSISTANT_SESSION_SELECTION, ASSISTANT_SESSION_TEXT_BYTES,
    ASSISTANT_SESSIONS_PAGE, ASSISTANT_THREADS_PAGE, ASSISTANT_TOPIC_EVIDENCE,
    ASSISTANT_TOPIC_EVIDENCE_PAGE, ASSISTANT_TOPIC_GAPS, ASSISTANT_TOPIC_HISTORY,
    ASSISTANT_TOPIC_HYPOTHESES, ASSISTANT_TOPIC_QUESTIONS, ASSISTANT_TOPIC_STOPPING,
    ASSISTANT_TOPICS, ASSISTANT_TOPICS_PAGE, ASSISTANT_WATCH_DECISIONS_PER_DAY,
    ASSISTANT_WATCH_DECISIONS_SHOWN, ASSISTANT_WATCH_MIN_POLL_SECS, ASSISTANT_WATCHES_PAGE,
    ASSISTANT_WORK_EVIDENCE, ASSISTANT_WORK_HISTORY, ASSISTANT_WORK_INSTRUCTION_BYTES,
    ASSISTANT_WORK_PAGE, ASSISTANT_WORK_SUMMARY_BYTES, ASSISTANT_WORKBENCH_PAGE,
    AssistantApprovalDecision, AssistantApprovalEffect, AssistantApprovalKind,
    AssistantApprovalLocalReason, AssistantApprovalNotice, AssistantApprovalRow,
    AssistantApprovalState, AssistantApprovalsAction, AssistantApprovalsReply,
    AssistantApprovalsRequest, AssistantApprovalsResult, AssistantAttachmentCapabilityReply,
    AssistantAttachmentId, AssistantAttachmentInfo, AssistantAttachmentMedia,
    AssistantAttachmentMissing, AssistantAttachmentRef, AssistantAttachmentRefusal,
    AssistantAttachmentSupport, AssistantAutomationAccess, AssistantAutomationAction,
    AssistantAutomationChange, AssistantAutomationEdit, AssistantAutomationKind,
    AssistantAutomationReply, AssistantAutomationRequest, AssistantAutomationResult,
    AssistantAutomationRow, AssistantAutomationSource, AssistantAutomationStatus,
    AssistantAutomationTiming, AssistantBackgroundMode, AssistantBudgetResource,
    AssistantCapabilitiesAction, AssistantCapabilitiesReply, AssistantCapabilitiesRequest,
    AssistantCapabilitiesResult, AssistantCapabilitySurface, AssistantChatBudget,
    AssistantChatBudgetResource, AssistantChatBudgetRow, AssistantChatDisclosure,
    AssistantChatDisclosureKind, AssistantChatRoute, AssistantChatSettingsAction,
    AssistantChatSettingsChange, AssistantChatSettingsRefusal, AssistantChatSettingsReply,
    AssistantChatSettingsRequest, AssistantChatSettingsResult, AssistantChatTool,
    AssistantChatToolClass, AssistantChecklistItem, AssistantComparedResult,
    AssistantContactAction, AssistantContactChange, AssistantContactKind, AssistantContactLookBack,
    AssistantContactLookBackSetting, AssistantContactMode, AssistantContactOffer,
    AssistantContactQuiet, AssistantContactReason, AssistantContactReply, AssistantContactRequest,
    AssistantContactResult, AssistantContactRule, AssistantContactSource, AssistantContactTarget,
    AssistantContactTopic, AssistantContactTopics, AssistantContactTopicsChange,
    AssistantContactView, AssistantConversationClass, AssistantConversationMemory,
    AssistantDecidableResult, AssistantDecisionRecord, AssistantDefenseAction,
    AssistantDefenseAnswer, AssistantDefenseAssignment, AssistantDefenseChange,
    AssistantDefenseCheckLimits, AssistantDefenseCheckSource, AssistantDefenseChecks,
    AssistantDefenseChecksState, AssistantDefenseChoices, AssistantDefenseConfidence,
    AssistantDefenseContact, AssistantDefenseControl, AssistantDefenseControlKind,
    AssistantDefenseCurrentChecks, AssistantDefenseDecision, AssistantDefenseDecisionUse,
    AssistantDefenseDuty, AssistantDefenseEvidence, AssistantDefenseField,
    AssistantDefenseFieldValue, AssistantDefenseGrant, AssistantDefenseLearnedField,
    AssistantDefenseLearning, AssistantDefenseLesson, AssistantDefenseLessonKind,
    AssistantDefenseLessonOrigin, AssistantDefenseLessonSource, AssistantDefenseMissing,
    AssistantDefenseObservation, AssistantDefensePermittedChecks, AssistantDefensePolicy,
    AssistantDefenseProcessor, AssistantDefenseReply, AssistantDefenseRequest,
    AssistantDefenseResult, AssistantDefenseScope, AssistantDefenseSuggestion,
    AssistantDefenseSuggestionState, AssistantDefenseView, AssistantDefenseWork,
    AssistantDefenseWorkKind, AssistantDefenseWorkState, AssistantDefinitionChoice,
    AssistantDeviceRight, AssistantDeviceRow, AssistantDeviceState, AssistantDevicesAction,
    AssistantDevicesReply, AssistantDevicesRequest, AssistantDevicesResult, AssistantEffectiveTurn,
    AssistantEvidenceStance, AssistantEvidenceState, AssistantFactSuggestion, AssistantGoalDetails,
    AssistantGoalDraftState, AssistantGoalPriority, AssistantGoalRow, AssistantHistoryAttachment,
    AssistantHistoryV2Message, AssistantHistoryV2Page, AssistantHistoryV2Request,
    AssistantHumanAction, AssistantHypothesis, AssistantHypothesisActor,
    AssistantHypothesisProposal, AssistantHypothesisStatus, AssistantHypothesisStep,
    AssistantInboxReply, AssistantInstalledDefinition, AssistantIntentBlock, AssistantIntentBody,
    AssistantIntentCondition, AssistantIntentDecision, AssistantIntentEnd, AssistantIntentQuestion,
    AssistantIntentReceipt, AssistantIntentRepeat, AssistantIntentRow, AssistantIntentRule,
    AssistantIntentSource, AssistantIntentState, AssistantIntentTarget, AssistantIntentTargetKind,
    AssistantIntentWeekday, AssistantIntentWish, AssistantIntentsAction, AssistantIntentsReply,
    AssistantIntentsRequest, AssistantIntentsResult, AssistantLearnedField,
    AssistantLearnedPreference, AssistantLearnedValue, AssistantLearningAction,
    AssistantLearningActivityReason, AssistantLearningActivityRow, AssistantLearningActivityState,
    AssistantLearningControlAction, AssistantLearningControlChange, AssistantLearningControlReply,
    AssistantLearningControlRequest, AssistantLearningControlResult, AssistantLearningDestination,
    AssistantLearningEvidence, AssistantLearningField, AssistantLearningFieldRow,
    AssistantLearningMode, AssistantLearningNote, AssistantLearningNoteChange,
    AssistantLearningNoteEffect, AssistantLearningNoteFieldRow, AssistantLearningNoteMode,
    AssistantLearningNoteRefusal, AssistantLearningNoteSubject, AssistantLearningPolicy,
    AssistantLearningProposal, AssistantLearningReader, AssistantLearningRefusal,
    AssistantLearningReply, AssistantLearningRequest, AssistantLearningResult,
    AssistantLearningScope, AssistantLearningSharedCopy, AssistantLearningSlot,
    AssistantLearningSlotRow, AssistantLearningSource, AssistantLearningValue,
    AssistantLifecycleAction, AssistantLifecycleChange, AssistantLifecycleReply,
    AssistantLifecycleRequest, AssistantLinkedSchedule, AssistantMemoryAccess,
    AssistantMemoryAction, AssistantMemoryCandidateAction, AssistantMemoryCandidateDraft,
    AssistantMemoryCandidateOrigin, AssistantMemoryCandidateReason,
    AssistantMemoryCandidateReceipt, AssistantMemoryCandidateResult, AssistantMemoryCandidateRow,
    AssistantMemoryCandidateSource, AssistantMemoryCandidateState, AssistantMemoryCandidateTarget,
    AssistantMemoryDisclosure, AssistantMemoryGrantAction, AssistantMemoryGrantOffer,
    AssistantMemoryGrantProposal, AssistantMemoryGrantResult, AssistantMemoryGrantRight,
    AssistantMemoryGrantRow, AssistantMemoryGrantState, AssistantMemoryHeldRight,
    AssistantMemoryLearning, AssistantMemoryNarrowing, AssistantMemoryPreset,
    AssistantMemoryProcessor, AssistantMemoryProfileAction, AssistantMemoryProfileSource,
    AssistantMemoryProfileView, AssistantMemoryReleaseAction, AssistantMemoryReleaseOffer,
    AssistantMemoryReleaseProcessor, AssistantMemoryReleaseResult, AssistantMemoryReleaseRow,
    AssistantMemoryReply, AssistantMemoryRequest, AssistantMemoryResult, AssistantMemoryRetention,
    AssistantMemoryRight, AssistantMemoryRow, AssistantMemorySettingsAction,
    AssistantMemorySettingsResult, AssistantMemorySettingsRow, AssistantMemorySource,
    AssistantMemorySourceKind, AssistantMemorySourceResidence, AssistantMemorySpaceSettings,
    AssistantMemoryTranscript, AssistantModelChoice, AssistantNoteAuthor, AssistantNoteContent,
    AssistantNoteLink, AssistantNoteLinkKind, AssistantNoteLinkRef, AssistantNoteLinkState,
    AssistantNoteRelation, AssistantNoteRelationKind, AssistantNoteRow, AssistantNoteSuggestion,
    AssistantNoteTarget, AssistantNotebook2Action, AssistantNotebook2Change,
    AssistantNotebook2Edit, AssistantNotebook2Reply, AssistantNotebook2Request,
    AssistantNotebook2Result, AssistantNotebook2Row, AssistantNoticeKind, AssistantNoticeRow,
    AssistantNoticeSource, AssistantNoticesAction, AssistantNoticesReply, AssistantNoticesRequest,
    AssistantNoticesResult, AssistantOpenWorkDecision, AssistantOpenWorkRow,
    AssistantOpenWorkState, AssistantOperatorRoute, AssistantOutreachAction,
    AssistantOutreachChange, AssistantOutreachContact, AssistantOutreachReply,
    AssistantOutreachRequest, AssistantOutreachResult, AssistantPermissionsReply,
    AssistantPersonaAge, AssistantPersonaAnniversary, AssistantPersonaChange,
    AssistantPersonaDifference, AssistantPersonaDocument, AssistantPersonaEdit,
    AssistantPersonaEditorAction, AssistantPersonaEditorReply, AssistantPersonaEditorRequest,
    AssistantPersonaEditorResult, AssistantPersonaField, AssistantPersonaFieldEdit,
    AssistantPersonaFieldRow, AssistantPersonaHistoryRow, AssistantPersonaInitiative,
    AssistantPersonaLeapDay, AssistantPersonaLearnedDifference, AssistantPersonaLearning,
    AssistantPersonaLearningMode, AssistantPersonaMonthDay, AssistantPersonaOrigin,
    AssistantPersonaRefusal, AssistantPersonaRevisionReply, AssistantPersonaSource,
    AssistantPersonaUnmapped, AssistantPersonaValue, AssistantPlanRow, AssistantPlanningAction,
    AssistantPlanningChange, AssistantPlanningReply, AssistantPlanningRequest,
    AssistantPlanningResult, AssistantPolicyAction, AssistantPolicyBudget, AssistantPolicyChange,
    AssistantPolicyDeletion, AssistantPolicyDifference, AssistantPolicyLimitSource,
    AssistantPolicyReply, AssistantPolicyRequest, AssistantPolicyResult, AssistantPolicyRetention,
    AssistantPolicySettings, AssistantPolicyStatus, AssistantPolicyUsage, AssistantPolicyView,
    AssistantPresence, AssistantPresenceReason, AssistantPresenceState, AssistantProjectAction,
    AssistantProjectRefusal, AssistantProjectReply, AssistantProjectRequest,
    AssistantProjectResult, AssistantProjectRow, AssistantProviderError,
    AssistantProvisioningAction, AssistantProvisioningChange, AssistantProvisioningPreview,
    AssistantProvisioningRefusal, AssistantProvisioningReply, AssistantProvisioningRequest,
    AssistantProvisioningResult, AssistantProvisioningStorage, AssistantProvisioningSubject,
    AssistantProvisioningTarget, AssistantQueueChoice, AssistantQuietHours, AssistantRecurrence,
    AssistantRecurrenceEnd, AssistantRecurrenceRule, AssistantResearchEgress,
    AssistantResearchFinding, AssistantResearchMethod, AssistantResearchMode,
    AssistantResearchReport, AssistantResultContent, AssistantResultDecision,
    AssistantResultDecisionAction, AssistantResultDecisionChange, AssistantResultDecisionReply,
    AssistantResultDecisionRequest, AssistantResultDecisionResult, AssistantResultGap,
    AssistantResultReference, AssistantResultTarget, AssistantRetirementArea,
    AssistantRetirementCount, AssistantRetirementInventory, AssistantRouteInput,
    AssistantRouteStatus, AssistantRunChange, AssistantRunGap, AssistantRunOutcome,
    AssistantRunRow, AssistantScheduleChange, AssistantScheduleChoice, AssistantScheduleKind,
    AssistantScheduleRow, AssistantScheduleStatus, AssistantSchedulingAction,
    AssistantSchedulingReply, AssistantSchedulingRequest, AssistantSchedulingResult,
    AssistantSensitivity, AssistantSessionAction, AssistantSessionChange,
    AssistantSessionControlState, AssistantSessionEvent, AssistantSessionGrant,
    AssistantSessionMessage, AssistantSessionReceipt, AssistantSessionReply,
    AssistantSessionRequest, AssistantSessionResult, AssistantSessionRight, AssistantSessionRow,
    AssistantSessionScope, AssistantSessionState, AssistantSettingsReply, AssistantSetupExpiry,
    AssistantSetupExtendedHealth, AssistantSetupHandoff, AssistantSetupHealth,
    AssistantSetupHealthAction, AssistantSetupHealthCheck, AssistantSetupHealthReason,
    AssistantSetupHealthRow, AssistantSetupHealthState, AssistantSetupPlanState,
    AssistantSetupProposal, AssistantSetupReply, AssistantSetupStep, AssistantSetupStepAction,
    AssistantSetupStepId, AssistantSetupStepReason, AssistantSetupStepState,
    AssistantSetupStepTarget, AssistantSetupSteps, AssistantSetupTopology,
    AssistantSubmitV2Outcome, AssistantSubmitV2Reply, AssistantSubmitV2Request, AssistantTaskRow,
    AssistantThreadChange, AssistantThreadId, AssistantThreadRefusal, AssistantThreadRow,
    AssistantThreadsAction, AssistantThreadsReply, AssistantThreadsRequest, AssistantThreadsResult,
    AssistantToolAccess, AssistantToolParity, AssistantToolRow, AssistantToolUnavailable,
    AssistantTopic, AssistantTopicChange, AssistantTopicContent, AssistantTopicEdit,
    AssistantTopicEvidence, AssistantTopicHypothesis, AssistantTopicRow, AssistantTopicState,
    AssistantTopicsAction, AssistantTopicsReply, AssistantTopicsRequest, AssistantTopicsResult,
    AssistantTranscriptResidence, AssistantTurnPurpose, AssistantTurnRestriction,
    AssistantUsedTool, AssistantUsedToolKind, AssistantUsedToolOutcome, AssistantWatchChange,
    AssistantWatchDecisionKind, AssistantWatchDecisionLimits, AssistantWatchDecisionMissing,
    AssistantWatchDecisionOutcome, AssistantWatchDecisionRow, AssistantWatchDecisionsAction,
    AssistantWatchDecisionsChange, AssistantWatchDecisionsResult, AssistantWatchDecisionsStatus,
    AssistantWatchDecisionsSwitch, AssistantWatchDecisionsTerms, AssistantWatchDecisionsWait,
    AssistantWatchEvent, AssistantWatchField, AssistantWatchFreshness, AssistantWatchGap,
    AssistantWatchGapReason, AssistantWatchPredicate, AssistantWatchRefusal, AssistantWatchRow,
    AssistantWatchSource, AssistantWatchStatus, AssistantWatchesAction, AssistantWatchesReply,
    AssistantWatchesRequest, AssistantWatchesResult, AssistantWeekday, AssistantWorkAttribution,
    AssistantWorkCause, AssistantWorkChange, AssistantWorkControlAction, AssistantWorkControlReply,
    AssistantWorkControlRequest, AssistantWorkControlResult, AssistantWorkControlTarget,
    AssistantWorkDetail, AssistantWorkEvidence, AssistantWorkFilter, AssistantWorkGap,
    AssistantWorkKind, AssistantWorkListAction, AssistantWorkListReply, AssistantWorkListRequest,
    AssistantWorkListResult, AssistantWorkOpen, AssistantWorkOperation, AssistantWorkOutcome,
    AssistantWorkParty, AssistantWorkPlanKind, AssistantWorkPlanRef, AssistantWorkReceipt,
    AssistantWorkResultRef, AssistantWorkRights, AssistantWorkRow, AssistantWorkState,
    AssistantWorkTransition, AssistantWorkUsage, AssistantWorkWaiting, AssistantWorkbenchAction,
    AssistantWorkbenchReply, AssistantWorkbenchRequest, AssistantWorkbenchResult,
    AssistantWorkingContext, MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS,
    MAX_ASSISTANT_PROVIDER_ERROR_CHARS, MAX_ASSISTANT_SUBMIT_V2_MESSAGE_BYTES,
    MAX_ASSISTANT_TURN_PURPOSES, assistant_fact_name,
};
#[cfg(feature = "onion")]
pub use harw_protocol::uia::{
    ASSISTANT_BRIEF_BYTES, ASSISTANT_CONTRIBUTION_ARTIFACTS, ASSISTANT_CONTRIBUTION_CRITERIA,
    ASSISTANT_CONTRIBUTION_DEPENDENCIES, ASSISTANT_CONTRIBUTION_FINDINGS,
    ASSISTANT_COOPERATION_PAGE, ASSISTANT_COOPERATION_ROWS, ASSISTANT_GROUP_MEMBERS,
    ASSISTANT_PROPOSAL_PAGE, AssistantBlockedReason, AssistantCheckOutcome, AssistantContribution,
    AssistantContributionCheck, AssistantContributionKind, AssistantContributionReceipt,
    AssistantContributionResult, AssistantContributionSpec, AssistantContributionState,
    AssistantCooperationAction, AssistantCooperationChange, AssistantCooperationGrant,
    AssistantCooperationReply, AssistantCooperationRequest, AssistantCooperationResult,
    AssistantGrantPreview, AssistantGroup, AssistantGroupBudget, AssistantGroupContent,
    AssistantGroupGoal, AssistantGroupMember, AssistantGroupRole, AssistantProposalGrant,
    AssistantSharedItem, AssistantStepEvidence, AssistantStepProposal, AssistantWishState,
    AssistantWorkGrant, AssistantWorkWish,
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
#[cfg(feature = "onion")]
pub use harw_types::{NodeId, ThreadId};
pub use harwness::Harwness;
pub use ids::SessionId;
pub use media::Image;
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
    AgentGraphV1, AgentJobV1, AgentNodeV1, IsolatedMemoryV1, NewProjectV1, ObservationCursorV1,
    ObservationPageV1, ObservedGoalV1, ObservedKanbanV1, ObservedPlanV1, OutgoingAttachment,
    PendingProjectCreationV1, PendingProjectMemoryChangeV1, PlanStatusSnapshotV1,
    ProjectCreateRefusalV1, ProjectCreationV1, ProjectFolderDecisionV1, ProjectMemoryChangeV1,
    ProjectMemorySettingsV1, ProjectMemorySourceV1, ProjectMemoryStateV1, ProjectMemoryUpdateV1,
    ProjectMemoryV1, ProjectNameV1, ProjectSourcePinV1, RemoteAttachment, RemoteBuilder,
    PairedAppPort, RemoteHarwness, RemoteSession, RemoteSessionInfo, SessionRowV1, WorkspaceV1,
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
    TerminalRef, TerminalRefusal, TerminalRenewal, TerminalSize, TerminalSnapshot, TerminalState,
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
