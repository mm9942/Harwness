//! Native client for Harw's Android phone-test app.

// The onion transport's nested async futures exceed the default query depth
// when computing their layouts, as in the CLI and TUI crates.
#![recursion_limit = "256"]

#[cfg(all(feature = "android-vpn", unix))]
mod android_vpn_jni;
mod backend;
mod chatgpt_local;
mod claude_local;
mod codex_local;
mod core;
mod device;
#[cfg(feature = "local-host")]
mod device_memory;
mod device_tools;
pub mod diagnostics;
mod dod;
mod dod_counts;
#[cfg(all(unix, feature = "fleet-hub-custody"))]
mod fleet_hub_custody;
#[cfg(all(unix, feature = "fleet-hub-publisher"))]
mod fleet_hub_publisher;
mod handoff;
mod home;
mod host_tools;
mod hybrid;
mod identity;
#[cfg(feature = "local-host")]
mod image_edit;
mod image_edit_mobile;
mod listener;
mod local;
mod local_vision;
mod manage;
mod mission;
mod models;
mod monitor;
mod overview;
#[cfg(feature = "app-provider-management")]
pub mod offline_frontend;
#[cfg(feature = "app-provider-management")]
pub use offline_frontend::{IntroAdmission, check_onboarding_intro};
#[cfg(all(feature = "vault-uia-native", unix))]
#[allow(dead_code)] // Requires an enrolled Library owner and Android bridge.
mod private_library;
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
mod private_library_caption;
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
mod private_library_jni;
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
mod private_library_owner;
mod projection;
mod provider;
mod providers;
#[cfg(feature = "app-provider-management")]
pub use providers::adapter::series::{SeriesOwner, SeriesValue, series_document};
#[cfg(feature = "app-provider-management")]
pub use providers::adapter::{AdapterCapability, AdapterManifest, AppAdapterSession, ReviewedSelection, RoleFence, SelectionError};
#[cfg(feature = "app-provider-management")]
pub use providers::analysis::{
    AnalysisFinding, AnalysisInput, AnalysisPartition, AnalysisPermit, AnalysisRequestReview,
    AnalysisResult, AnalysisReview, AnalysisSpan, ContinuityKind, VerificationKind,
    ExternalAnalysisBatch, ExternalAnalysisReceipt, ExternalAnalysisRoute,
};
#[cfg(feature = "app-provider-management")]
pub use providers::content::{
    ContentCandidate, ContentFrame, ContentPermit, ContentSource,
    RendererLiteral, RendererProjection, RendererUsage,
};
mod qr;
mod secrets;
mod session_title;
mod setup_status;
#[cfg(feature = "local-host")]
mod temporary_chat;
mod types;
mod uia;
#[cfg(all(feature = "vault-pin-native", target_os = "android"))]
mod vault_pin_jni;
#[cfg(all(feature = "vault-pin-native", any(target_os = "android", test)))]
mod vault_pin_kdf;
// Vault adapter and Android entry point are the next integration gate.
#[cfg(feature = "local-host")]
#[allow(dead_code)]
mod uia_room;
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
mod uia_room_chat_jni;
#[cfg(all(feature = "vault-uia-native", unix))]
#[allow(dead_code)] // Explicit enrollment; no Android or JNI entry point.
mod uia_room_enrollment;
#[cfg(all(feature = "vault-uia-native", unix))]
#[allow(dead_code)] // Native-only owner; not accessible from the APK or JNI.
mod uia_room_handoff;
#[cfg(all(feature = "vault-uia-jni", target_os = "android"))]
mod uia_room_jni;
#[cfg(all(feature = "vault-uia-chat", unix, any(target_os = "android", test)))]
mod uia_room_operations;
#[cfg(all(feature = "vault-uia-jni", unix))]
#[allow(dead_code)] // No interface to submit/read a chat from Kotlin yet.
mod uia_room_registry;
#[cfg(any(feature = "local-host", all(feature = "vault-uia-native", unix), test))]
#[allow(dead_code)]
mod uia_room_store;
#[cfg(all(feature = "vault-uia-native", unix))]
#[allow(dead_code)] // Never reachable without the future authenticated vault owner.
mod uia_room_vault;
#[cfg(test)]
mod vision_admission;
#[cfg(test)]
mod vision_batch;

pub use chatgpt_local::{ChatgptLocal, ChatgptLocalStatus};
pub use claude_local::{ClaudeLocal, ClaudeLocalStatus};
pub use codex_local::{CodexLocal, CodexLocalStatus, CodexSignInStart};
pub use core::auto_title::{AutoTitleAccess, AutoTitlePublication, AutoTitleSeedPair};
pub use core::cloud_assistant::{
    CloudAssistantAccess, MobileCloudAssistantSharedCommand, MobileCloudAssistantSharedDevice,
    MobileCloudAssistantSharedSnapshot, MobileCloudAssistantSharedStatus,
    MobileCloudAssistantSnapshot, MobileCloudAssistantStatus, MobileCloudAssistantTurn,
};
pub use core::device_access::{
    MobileDeviceAccessApproval, MobileDeviceAccessAsk, MobileDeviceAccessAssistant,
    MobileDeviceAccessChoice, MobileDeviceAccessDecidedBy, MobileDeviceAccessDecision,
    MobileDeviceAccessDefault, MobileDeviceAccessDetail, MobileDeviceAccessEnd,
    MobileDeviceAccessError, MobileDeviceAccessFailure, MobileDeviceAccessKind,
    MobileDeviceAccessOwn, MobileDeviceAccessPage, MobileDeviceAccessRequest,
    MobileDeviceAccessReview, MobileDeviceAccessReviewed, MobileDeviceAccessRight,
    MobileDeviceAccessState, MobileDeviceAccessTerm,
};
#[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
pub use core::dod_link::wake::MobileDodWakeState;
#[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
pub use core::dod_overview::MobileDodOverview;
#[cfg(feature = "onion")]
pub use core::endpoint::{
    MobileEndpoint, MobileEndpointActivity, MobileEndpointEvent, MobileEndpointOperation,
    MobileEndpointReply, MobileEndpointReview, MobileEndpointStage, MobileEndpointStatus,
    MobileEndpointVisit,
};
pub use core::personal_uia::{
    MobileAskingDraft, MobileAskingMode, MobileAskingPermission, MobileAskingState,
    MobileAssistantProjectRefusal, MobileAssistantProjectRow, MobileAssistantProjectsCommand,
    MobileAssistantProjectsPage, MobileAssistantProjectsResult, MobileAssistantSessionChange,
    MobileAssistantSessionChat, MobileAssistantSessionMessage, MobileAssistantSessionOperation,
    MobileAssistantSessionOutcome, MobileAssistantSessionRequest, MobileAssistantSessionRights,
    MobileAssistantSessionRow, MobileAssistantSessionState, MobileAssistantSessionsCommand,
    MobileAssistantSessionsPage, MobileAssistantSessionsResult, MobileAssistantSessionsReview,
    MobileAssistantToolAccess, MobileAssistantToolCoverage, MobileAssistantToolGroup,
    MobileAssistantToolReason, MobileAssistantToolRow, MobileAssistantToolSurface,
    MobileAssistantToolsNext, MobileAssistantToolsPage, MobileAssistantToolsResult,
    MobileAutomationChange, MobileAutomationEnd, MobileAutomationKind, MobileAutomationResearch,
    MobileAutomationRow, MobileAutomationRule, MobileAutomationSource, MobileAutomationStatus,
    MobileAutomationStep, MobileAutomationTiming, MobileAutomationView, MobileBlockedReason,
    MobileChatSettingsBudget, MobileChatSettingsBudgetRow, MobileChatSettingsChange,
    MobileChatSettingsCommand, MobileChatSettingsDisclosure, MobileChatSettingsDisclosureKind,
    MobileChatSettingsPage, MobileChatSettingsPurpose, MobileChatSettingsRefusal,
    MobileChatSettingsResource, MobileChatSettingsRestriction, MobileChatSettingsResult,
    MobileChatSettingsReview, MobileChatSettingsRoute, MobileChatSettingsWorkingContext,
    MobileChatTool, MobileChatToolClass, MobileCheckOutcome, MobileComparison, MobileComparisonRow,
    MobileContactChange, MobileContactCommand, MobileContactFeedback, MobileContactKind,
    MobileContactLookBack, MobileContactLookBackSetting, MobileContactMode, MobileContactOffer,
    MobileContactPage, MobileContactQuiet, MobileContactResult, MobileContactReview,
    MobileContactRule, MobileContactSource, MobileContactTopic, MobileContribution,
    MobileContributionCheck, MobileContributionDraft, MobileContributionKind,
    MobileContributionOutput, MobileContributionReceipt, MobileContributionSpec,
    MobileContributionState, MobileDefenseAnswer, MobileDefenseAssignment, MobileDefenseChange,
    MobileDefenseCheckLimits, MobileDefenseCheckSource, MobileDefenseChecks,
    MobileDefenseChecksState, MobileDefenseCommand, MobileDefenseConfidence, MobileDefenseControl,
    MobileDefenseControlChange, MobileDefenseCurrentChecks, MobileDefenseDecision,
    MobileDefenseDecisionUse, MobileDefenseDuty, MobileDefenseEvidence, MobileDefenseField,
    MobileDefenseFieldAction, MobileDefenseFieldValue, MobileDefenseFinding, MobileDefenseGrant,
    MobileDefenseHumanAction, MobileDefenseLearnedField, MobileDefenseLearning,
    MobileDefenseLesson, MobileDefenseLessonKind, MobileDefenseLessonOrigin,
    MobileDefenseLessonSource, MobileDefenseLimits, MobileDefenseMissing, MobileDefenseObservation,
    MobileDefensePage, MobileDefensePermittedChecks, MobileDefenseProcessor, MobileDefenseQuiet,
    MobileDefenseResult, MobileDefenseReview, MobileDefenseScope, MobileDefenseSeverity,
    MobileDefenseSuggestion, MobileDefenseSuggestionState, MobileDefenseTerms, MobileDefenseWork,
    MobileDefenseWorkKind, MobileDefenseWorkState, MobileEvidenceStance, MobileEvidenceState,
    MobileGoalDetails, MobileGoalDraftState, MobileGoalInput, MobileGoalPriority,
    MobileGrantPreview, MobileHypothesis, MobileHypothesisActor, MobileHypothesisProposal,
    MobileHypothesisStatus, MobileHypothesisStep, MobileLearnedField, MobileLearnedPreference,
    MobileLearningActivityReason, MobileLearningActivityRow, MobileLearningActivityState,
    MobileLearningChange, MobileLearningCommand, MobileLearningConfidence, MobileLearningCopy,
    MobileLearningCopyState, MobileLearningDestination, MobileLearningEvidence,
    MobileLearningFieldRow, MobileLearningMode, MobileLearningNote, MobileLearningNoteAction,
    MobileLearningNoteAssertion, MobileLearningNoteEffect, MobileLearningNoteField,
    MobileLearningNoteMode, MobileLearningNoteRefusal, MobileLearningNoteSource,
    MobileLearningNoteState, MobileLearningNoteSubject, MobileLearningPage, MobileLearningPolicy,
    MobileLearningProposal, MobileLearningReader, MobileLearningRefusal, MobileLearningResult,
    MobileLearningReview, MobileLearningRow, MobileLearningScope, MobileLearningSource,
    MobileLearningValue, MobileMemoryAccess, MobileMemoryDisclosure, MobileMemoryGrantProposal,
    MobileMemoryGrantRight, MobileMemoryGrantRow, MobileMemoryGrantState, MobileMemoryHeldRight,
    MobileMemoryLearning, MobileMemoryMessage, MobileMemoryPick, MobileMemoryPickStatus,
    MobileMemoryPicks, MobileMemoryPreset, MobileMemoryProcessor, MobileMemoryProfile,
    MobileMemoryProfileChoice, MobileMemoryProfileScope, MobileMemoryProfileSource,
    MobileMemoryReleaseProcessor, MobileMemoryReleaseRow, MobileMemoryReleases,
    MobileMemoryRetention, MobileMemoryRight, MobileMemoryRow, MobileMemorySettingsRow,
    MobileMemorySource, MobileMemorySourceKind, MobileMemorySourceResidence,
    MobileMemoryTranscriptResidence, MobileOpenWork, MobileOpenWorkState, MobileOutreachChange,
    MobileOutreachContact, MobilePersonaAge, MobilePersonaAnniversary, MobilePersonaCommand,
    MobilePersonaDifference, MobilePersonaDocument, MobilePersonaEdit, MobilePersonaField,
    MobilePersonaInitiative, MobilePersonaLeapDay, MobilePersonaLearnedDifference,
    MobilePersonaLearnedValue, MobilePersonaLearningMode, MobilePersonaLearningRule,
    MobilePersonaMonthDay, MobilePersonaOrigin, MobilePersonaPage, MobilePersonaRefusal,
    MobilePersonaResult, MobilePersonaReview, MobilePersonaRevision, MobilePersonaRow,
    MobilePersonaSource, MobilePersonaUnmapped, MobilePersonaValue, MobilePersonalUiaActivityKind,
    MobilePersonalUiaActivityReference, MobilePersonalUiaActivityRefresh,
    MobilePersonalUiaActivityState, MobilePersonalUiaActivityStatus, MobilePersonalUiaAlert,
    MobilePersonalUiaAppliedTurn, MobilePersonalUiaAvailability, MobilePersonalUiaCapability,
    MobilePersonalUiaChecklistItem, MobilePersonalUiaChoice, MobilePersonalUiaConversationPage,
    MobilePersonalUiaCyclePreview, MobilePersonalUiaCycleStartResult, MobilePersonalUiaDevice,
    MobilePersonalUiaDeviceRight, MobilePersonalUiaDeviceState, MobilePersonalUiaDevices,
    MobilePersonalUiaDevicesResult, MobilePersonalUiaDevicesReview, MobilePersonalUiaFile,
    MobilePersonalUiaFileContent, MobilePersonalUiaFileKind, MobilePersonalUiaFileLimits,
    MobilePersonalUiaFileMissing, MobilePersonalUiaFileOffer, MobilePersonalUiaFileRefusal,
    MobilePersonalUiaFileStatus, MobilePersonalUiaFileSupport, MobilePersonalUiaFileUpload,
    MobilePersonalUiaFullNote, MobilePersonalUiaFunction, MobilePersonalUiaHistoryPage,
    MobilePersonalUiaInbox, MobilePersonalUiaInboxReview, MobilePersonalUiaLifecycle,
    MobilePersonalUiaLifecycleReview, MobilePersonalUiaLive, MobilePersonalUiaLiveEvent,
    MobilePersonalUiaLiveStatus, MobilePersonalUiaLiveStop, MobilePersonalUiaLiveUpdate,
    MobilePersonalUiaMessage, MobilePersonalUiaMessageFile, MobilePersonalUiaMessageFiles,
    MobilePersonalUiaMessageRole, MobilePersonalUiaModelChoice, MobilePersonalUiaNote,
    MobilePersonalUiaNoteChange, MobilePersonalUiaNoteContent, MobilePersonalUiaNoteHold,
    MobilePersonalUiaNoteLink, MobilePersonalUiaNoteLinkKind, MobilePersonalUiaNoteLinkState,
    MobilePersonalUiaNoteRelation, MobilePersonalUiaNoteSchedule,
    MobilePersonalUiaNoteScheduleChoice, MobilePersonalUiaNoteScheduleKind,
    MobilePersonalUiaNoteScheduleStatus, MobilePersonalUiaNoteTarget,
    MobilePersonalUiaNoteTargetKind, MobilePersonalUiaNoteTopic, MobilePersonalUiaNotice,
    MobilePersonalUiaNoticeAlert, MobilePersonalUiaNoticeAnswer, MobilePersonalUiaNoticeKind,
    MobilePersonalUiaNoticeResult, MobilePersonalUiaNoticeReview, MobilePersonalUiaNoticeSource,
    MobilePersonalUiaNotices, MobilePersonalUiaOwnerCommand, MobilePersonalUiaOwnerPage,
    MobilePersonalUiaOwnerResult, MobilePersonalUiaOwnerReview, MobilePersonalUiaPendingSend,
    MobilePersonalUiaPermissions, MobilePersonalUiaPresence, MobilePersonalUiaPresenceReason,
    MobilePersonalUiaPresenceState, MobilePersonalUiaPresentation, MobilePersonalUiaReceipt,
    MobilePersonalUiaReceiptStatus, MobilePersonalUiaRecovery, MobilePersonalUiaRun,
    MobilePersonalUiaRunChange, MobilePersonalUiaRunGap, MobilePersonalUiaRunOutcome,
    MobilePersonalUiaRunReport, MobilePersonalUiaSchedule, MobilePersonalUiaScheduleKind,
    MobilePersonalUiaScheduleStatus, MobilePersonalUiaSelection, MobilePersonalUiaSendProblem,
    MobilePersonalUiaSettings, MobilePersonalUiaSettingsReview, MobilePersonalUiaSettingsStatus,
    MobilePersonalUiaSetup, MobilePersonalUiaSetupExpiry, MobilePersonalUiaSetupExtendedHealth,
    MobilePersonalUiaSetupHealth, MobilePersonalUiaSetupHealthCheck,
    MobilePersonalUiaSetupHealthReason, MobilePersonalUiaSetupHealthRow,
    MobilePersonalUiaSetupHealthState, MobilePersonalUiaSetupOperation,
    MobilePersonalUiaSetupPlanState, MobilePersonalUiaSetupProposal, MobilePersonalUiaSetupStep,
    MobilePersonalUiaSetupStepAction, MobilePersonalUiaSetupStepId,
    MobilePersonalUiaSetupStepReason, MobilePersonalUiaSetupStepState,
    MobilePersonalUiaSetupStepTarget, MobilePersonalUiaSetupSteps, MobilePersonalUiaSetupTopology,
    MobilePersonalUiaSubmitResult, MobilePersonalUiaTranscript,
    MobilePersonalUiaTranscriptConversation, MobilePersonalUiaTranscriptMessage,
    MobilePersonalUiaTranscriptStep, MobilePersonalUiaVisit, MobilePersonalUiaWorkAttribution,
    MobilePersonalUiaWorkCause, MobilePersonalUiaWorkDetail,
    MobilePersonalUiaWorkDriverObservation, MobilePersonalUiaWorkEvidence,
    MobilePersonalUiaWorkFilter, MobilePersonalUiaWorkGap, MobilePersonalUiaWorkKind,
    MobilePersonalUiaWorkList, MobilePersonalUiaWorkOpen, MobilePersonalUiaWorkParty,
    MobilePersonalUiaWorkPlan, MobilePersonalUiaWorkPlanKind, MobilePersonalUiaWorkResult,
    MobilePersonalUiaWorkRow, MobilePersonalUiaWorkState, MobilePersonalUiaWorkTransition,
    MobilePersonalUiaWorkUsage, MobilePersonalUiaWorkWaiting, MobilePersonalUiaWorkbench,
    MobilePersonalUiaWorkbenchCommand, MobilePersonalUiaWorkbenchResult,
    MobilePersonalUiaWorkbenchReview, MobilePlanningItem, MobilePlanningSummary,
    MobilePolicyBudget, MobilePolicyCommand, MobilePolicyDeletion, MobilePolicyDifference,
    MobilePolicyMode, MobilePolicyPage, MobilePolicyResearch, MobilePolicyResource,
    MobilePolicyResult, MobilePolicyReview, MobilePolicySettings, MobilePolicySource,
    MobilePolicyState, MobilePolicyStepUp, MobilePolicyUsage, MobileProposal, MobileProposalAnswer,
    MobileProposalBlock, MobileProposalBody, MobileProposalCondition, MobileProposalDecision,
    MobileProposalEnd, MobileProposalList, MobileProposalQuestion, MobileProposalReceipt,
    MobileProposalRepeat, MobileProposalRequest, MobileProposalResult, MobileProposalReview,
    MobileProposalRule, MobileProposalState, MobileProposalTarget, MobileProposalTargetKind,
    MobileProposalsPage, MobileProvisioningAssistant, MobileProvisioningCommand,
    MobileProvisioningDefinition, MobileProvisioningPage, MobileProvisioningPolicyDifference,
    MobileProvisioningRefusal, MobileProvisioningResult, MobileProvisioningReview,
    MobileProvisioningUpdate, MobileRememberCommand, MobileRememberDraft, MobileRememberOutcome,
    MobileRememberPage, MobileRememberReason, MobileRememberReceipt, MobileRememberReview,
    MobileRememberRow, MobileRememberSubject, MobileRememberTarget, MobileRememberTargetState,
    MobileRememberView, MobileResultDecisionAnswer, MobileResultDecisionCheck,
    MobileResultDecisionCommand, MobileResultDecisionContent, MobileResultDecisionGap,
    MobileResultDecisionKind, MobileResultDecisionOutcome, MobileResultDecisionOutput,
    MobileResultDecisionPage, MobileResultDecisionRecord, MobileResultDecisionResult,
    MobileResultDecisionReview, MobileResultDecisionRow, MobileRetirementArea,
    MobileRetirementCount, MobileRetirementInventory, MobileReviewedSchedule, MobileRunNowState,
    MobileScheduleChange, MobileSensitivity, MobileSharedMemoryGrant, MobileSharedMemoryPurpose,
    MobileSharedMemoryRecipient, MobileSharedMemoryRecord, MobileSharedMemoryRight,
    MobileSharedMemorySpace, MobileSharedMemoryState, MobileSharedResult, MobileTaskAnswer,
    MobileTaskDraft, MobileTaskRecipient, MobileTaskShare, MobileTeam, MobileTeamContent,
    MobileTeamDraft, MobileTeamEvidence, MobileTeamGoal, MobileTeamGrant, MobileTeamMember,
    MobileTeamProposal, MobileTeamRole, MobileTeamSharedItem, MobileTeamStep, MobileTeamsChange,
    MobileTeamsCommand, MobileTeamsPage, MobileTeamsResult, MobileTeamsReview, MobileTeamsSection,
    MobileThreadChange, MobileThreadRefusal, MobileThreadRow, MobileThreadsCommand,
    MobileThreadsPage, MobileThreadsResult, MobileThreadsReview, MobileTopicChange,
    MobileTopicCheck, MobileTopicContent, MobileTopicDetail, MobileTopicEvidence,
    MobileTopicHypothesisDraft, MobileTopicRow, MobileTopicRun, MobileTopicState,
    MobileTopicTarget, MobileTopicsCommand, MobileTopicsPage, MobileTopicsResult,
    MobileTopicsReview, MobileUsedTool, MobileUsedToolKind, MobileUsedToolOutcome,
    MobileWatchChange, MobileWatchDecisionKind, MobileWatchDecisionLimits,
    MobileWatchDecisionMissing, MobileWatchDecisionOutcome, MobileWatchDecisionRow,
    MobileWatchDecisions, MobileWatchDecisionsSwitch, MobileWatchDecisionsWait, MobileWatchEvent,
    MobileWatchField, MobileWatchFreshness, MobileWatchGap, MobileWatchGapReason,
    MobileWatchPredicate, MobileWatchRefusal, MobileWatchRow, MobileWatchSource, MobileWatchStatus,
    MobileWatchesCommand, MobileWatchesPage, MobileWatchesResult, MobileWatchesReview,
    MobileWeekday, MobileWishState, MobileWorkApproval, MobileWorkApprovalDecision,
    MobileWorkApprovalEffect, MobileWorkApprovalKind, MobileWorkApprovalLocalReason,
    MobileWorkApprovalRequest, MobileWorkApprovalState, MobileWorkApprovalsCommand,
    MobileWorkApprovalsPage, MobileWorkApprovalsResult, MobileWorkApprovalsReview,
    MobileWorkControlCommand, MobileWorkControlJob, MobileWorkControlOperation,
    MobileWorkControlOutcome, MobileWorkControlPage, MobileWorkControlRequest,
    MobileWorkControlResult, MobileWorkControlReview, MobileWorkControlRights,
    MobileWorkGrantDraft, MobileWorkWish,
};
pub use core::project_memory::{
    MobileNewProject, MobileProjectConfirmation, MobileProjectCreateOutcome,
    MobileProjectCreateRefusal, MobileProjectFolderDecision, MobileProjectMemory,
    MobileProjectMemoryBadge, MobileProjectMemoryEdit, MobileProjectMemoryOutcome,
    MobileProjectMemorySettings, MobileProjectMemorySource, MobileProjectMemoryState,
    MobileProjectSourceSelection,
};
pub use core::prompt_images::PromptImageProgress;
#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
pub use core::route::managed::{
    MobileOnionRecoveryEndpoint, MobileOnionRecoveryProgress, MobileOnionRecoveryScan,
    MobileOnionRolloverCheckpointStore, MobileOnionRolloverPhase, MobileOnionRolloverReview,
    MobileOnionRolloverStatus, MobileOnionRolloverStorageError,
};
pub use core::session_board::{
    MobileBoardGoal, MobileBoardKanban, MobileBoardPlan, MobileSessionBoard,
};
pub use core::uia_model::MobileUiaModelAccess;
#[cfg(feature = "onion")]
pub use core::workspace::{
    MobileAgentWorkspace, MobileWorkspaceAgent, MobileWorkspaceError, MobileWorkspacePin,
    MobileWorkspaceRead, MobileWorkspaceSource, MobileWorkspaceTarget, MobileWorkspaceTools,
    MobileWorkspaceVisit, local_agent_workspace, stop_local_agent_workspace,
};
pub use core::{MobileApprovalAuthorization, MobileCore, MobileInterruptOutcome};
pub use dod::{
    MobileDodAssignedIncident, MobileDodAssignmentAdvice, MobileDodAssignmentDetail,
    MobileDodCandidate, MobileDodCandidateOperation, MobileDodCandidateProgress,
    MobileDodCandidateState, MobileDodConsequence, MobileDodContainment, MobileDodDefenseAction,
    MobileDodDefenseAudit, MobileDodDefenseAuditRow, MobileDodDefenseAuditState,
    MobileDodDefenseOutcome, MobileDodEvidence, MobileDodEvidenceSource, MobileDodPreference,
    MobileDodPrior, MobileDodPriorDecision, MobileDodRequiredApproval, MobileDodReversibility,
    MobileDodUncertainty,
};

pub use core::archive::{
    MobileArchiveBackend, MobileArchiveCheckpoint, MobileArchivePage,
    MobileArchiveRetainedRevision, MobileArchiveRewriteCause, MobileArchiveRole, MobileArchiveRow,
    MobileArchiveRowLocator, MobileArchiveScope,
};
pub use core::chat_files::{MobileChatFile, MobileChatFileScope, MobileStagedChatFile};
pub use core::cloud_files::{
    CloudBrowseError, MobileCancelEnd, MobileCopy, MobileCopyFile, MobileDownload,
    MobileDownloadFile, MobileExpectedFile, MobileFileBlock, MobileFileChange,
    MobileFileChangeResult, MobileFileDownload, MobileFileEntry, MobileFileExport, MobileFileMatch,
    MobileFileOperation, MobileFilePage, MobileFilePath, MobileFileSearch, MobileFileSource,
    MobileFileText, MobileFolderFile, MobileFolderFiles, MobileHostExport, MobileLocalRule,
    MobilePathEntry, MobilePathPage, MobileTargetRule, MobileTextChange, MobileTextPreview,
    MobileTextRebase, MobileTransfer, MobileTransferError, MobileTransferFailure,
    MobileTransferFile, MobileTransferHost, MobileTransferKind, MobileTransferRun,
    MobileTransferState, MobileTransfers, MobileTrashEntry, MobileTrashPage, MobileUpload,
    MobileUploadFile, TransferFileError, TransferFiles, TransferListener, TransferSink,
    TransferSource,
};
pub use core::cloud_library::{
    CloudLibraryCaptionAccess, CloudLibraryGeneratedCaption, MobileCloudLibraryAsset,
    MobileCloudLibraryCommand, MobileCloudLibraryReply, MobileCloudLibraryScope,
};
pub use core::local_assistant_sessions::{
    LocalAssistantSessionAccess, MobileLocalMemoryPage, MobileLocalReviewSource,
    local_memory_suggestions, memory_review_prompt, memory_review_selection,
};
pub use core::manual_cloud_work::ManualCloudWorkAccess;
pub use core::media_preview::{MobileMediaPreview, MobileMediaPreviewMode, MobileMediaScope};
#[cfg(feature = "onion")]
pub use core::operator_command::{
    MobileCommandCatalog, MobileCommandError, MobileCommandExpressionProfile, MobileCommandOutput,
    MobileCommandProfile, MobileCommandReceipt, MobileCommandRun, MobileCommandSource,
    MobileCommandState, MobileCommandStatus, MobileCommandUpdate,
};
#[cfg(feature = "onion")]
pub use core::remote_terminal::{
    MobileTerminalChoice, MobileTerminalDirectory, MobileTerminalError, MobileTerminalFrame,
    MobileTerminalOpen, MobileTerminalPartialInput, MobileTerminalPhase, MobileTerminalProfile,
    MobileTerminalReceipt, MobileTerminalResizeReceipt, MobileTerminalRow, MobileTerminalRowChange,
    MobileTerminalScreenUpdate, MobileTerminalSource, MobileTerminalStart, MobileTerminalStatus,
    MobileTerminalStreamIssue, MobileTerminalStyle, MobileTerminalWindow,
};
pub use device::{
    DeviceError, DeviceLimits, FileAccess, SafEntry, SafRoot, ShellExecutor, ShellOutput,
    ShellRequest, check_shell_request, device_limits, normalize_device_path,
};
#[cfg(feature = "local-host")]
pub use device_memory::{
    DeviceMemoryStore, HostedFactTicket, MobileDeviceMemoryApproval, MobileDeviceMemoryDestination,
    MobileDeviceMemoryError, MobileDeviceMemoryOrigin, MobileDeviceMemoryRow,
    MobileDeviceMemorySelector, MobileDeviceMemorySource, MobileDeviceMemorySpace,
    MobileDeviceMemoryTurn, MobileDeviceMemoryTurnState, MobileDeviceMemoryUse,
};
pub use device_tools::{device_tools_enabled, set_device_tools_enabled};
pub use dod::{
    MobileDodAnswer, MobileDodAnswerReceipt, MobileDodAnswerRequest, MobileDodCursor,
    MobileDodDispatchEvent, MobileDodDisposition, MobileDodFeedPage, MobileDodFeedRequest,
    MobileDodFinding, MobileDodHealthCoverage, MobileDodHistoryCursor, MobileDodHistoryPage,
    MobileDodHistoryRequest, MobileDodInbox, MobileDodIncidentEntry, MobileDodJournal,
    MobileDodJournalCursor, MobileDodOrigin, MobileDodOriginFact, MobileDodProbeCounters,
    MobileDodQuery, MobileDodQuestion, MobileDodQuestionCursor, MobileDodRead, MobileDodSensor,
    MobileDodSnapshot, MobileDodTerminalRow, MobileDodTicket, MobileDodVerdict,
    MobileDodVerdictCursor, MobileDodVerdictPage,
};
pub use dod_counts::MobileDodSeverityCounts;
#[cfg(all(unix, feature = "fleet-hub-custody"))]
pub use fleet_hub_custody::{
    FleetHubRoleInputs, MobileFleetHubCustody, MobileFleetHubCustodyError,
    MobileFleetHubKeyMaterialSink, MobileFleetHubKeyPin, MobileFleetHubKeyPreparation,
    MobileFleetHubKeyRetirement, MobileFleetHubKeyState, MobileFleetHubKeyStore,
};
#[cfg(all(unix, feature = "fleet-hub-publisher"))]
pub use fleet_hub_publisher::{
    AndroidFleetPublisherError, BoundAndroidFleetPublisher, MobileFleetHubAddress,
    MobileFleetHubAddressKey, MobileFleetHubAddressPhase, MobileFleetHubCandidate,
    MobileFleetHubOrigin, MobileFleetHubOwner, MobileFleetHubOwnerError, MobileFleetHubPhase,
    MobileFleetHubReview, MobileFleetHubReviewKind, MobileFleetHubSavedReceipts,
    MobileFleetHubStart, MobileFleetHubStatus, MobileFleetHubWorker, MobileFleetLocalIdentityError,
    MobileFleetWorkerProof, validate_fleet_hub_origin, validate_fleet_worker_session_profile,
};
pub use handoff::{HandOffReceipt, HandOffRequest, HandOffStage};
pub use host_tools::{
    HostSourceError, HostSources, MobileAssistantHost, MobileHostAction, MobileHostLine,
    MobileHostLineAnswer, MobileHostPlace, MobileHostPlaceKind, MobileHostQuestion,
    MobileHostReview, MobileHostToolsMode, host_tools_mode, set_host_tools_mode,
};
pub use hybrid::{
    ApiVisionChoice, ApiVisionObservation, ApiVisionStatus, HybridVisionChoice,
    HybridVisionProgress,
};
pub use identity::{
    generate_identity, parse_device_enrollment, parse_server_profile, sign_admin_enrollment,
};
pub use image_edit_mobile::{ApiImageEditAsset, ApiImageEditChoice, ApiImageEditDraft};
pub use listener::CoreListener;
pub use local::set_local_image_concurrency;
pub use local_vision::{
    LocalVisionChoice, LocalVisionImage, LocalVisionOutcome, LocalVisionProgress,
};
pub use models::{
    CatalogModel, ImportCheck, ImportVerdict, LocalModel, ModelFileState, ModelOrigin,
    ModelProgress, ModelVerification, commit_import, delete_model, discard_import, finalize_model,
    import_model, local_models, model_catalog, model_path,
};
pub use monitor::{MonitorGap, MonitorJob, MonitorSession, MonitorSnapshot};
pub use overview::{
    OverviewAgent, OverviewAgentDef, OverviewAgentGraph, OverviewAgents, OverviewGraphAgent,
    OverviewJob, OverviewJobDetail, OverviewJobEvent, OverviewJobs, OverviewSelectedAgent,
};
pub use provider::{ChatgptLinkAvailability, ChatgptProviderCredential, ChatgptProviderStatus};
#[cfg(feature = "app-provider-management")]
pub use providers::{LocalDocumentPermit,LocalDocumentReview,LocalChatReview, LocalChatCandidate, LocalChatPermit, LocalTranslationReview, LocalTranslationCandidate, LocalTranslationPermit, LocalPageRole, LocalPageLiteral, LocalPageFrame, LocalPagePatch, LocalPageCandidate, LocalPagePermit};
pub use providers::{AppFunction, AppModelAssignment, AppModelChoice, AppModelProvider,
    MobileImageInput, ProviderStore, activate_local_model, active_local_model};
pub use qr::{
    MobileQrError, ScannedEnrollment, ScannedProfile, decode_enrollment_code, decode_pairing_text,
    device_key_code, scan_enrollment_frame, scan_pairing_frame, scan_server_profile_frame,
    server_profile_code,
};
pub use secrets::{KeystoreError, KeystoreSecretResolver, PlatformKeystore};
pub use session_title::{SessionTitleApiChoice, SessionTitleLocalChoice, SessionTitleTurn};
pub use setup_status::{
    MobileDeviceSetup, MobileDeviceSetupCard, MobileDeviceSetupCheck, MobileDeviceSetupReason,
    MobileDeviceSetupState, device_setup_status,
};
#[cfg(feature = "local-host")]
pub use temporary_chat::{
    MobileTemporaryChatDestination, MobileTemporaryChatError, MobileTemporaryChatReply,
    TemporaryChat, TemporaryChatObserver,
};
pub use types::*;
pub use uia::{
    LocalAssistantSetup, MobileLocalMemoryProfile, UiaEditError, UiaExport, UiaField,
    UiaFieldChange, UiaFieldValue, UiaImportPreview, UiaModelChoice, UiaPersonaProblem,
    UiaPersonaSetup, UiaProfile, UiaRoomPersonaInfo, UiaSavedSetup, UiaSetup, UiaStore,
    UiaTransferError,
};

uniffi::setup_scaffolding!();

// Keep the component and its registration state in this owner library.
#[cfg(feature = "paired-app-owner")]
harw_app_paired_ffi::uniffi_reexport_scaffolding!();

#[cfg(test)]
mod tests;
