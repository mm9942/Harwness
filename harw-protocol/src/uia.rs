//! Persistent personal UIA discovery and presentation vocabulary.
//!
//! The request has no owner identity. Ingress must resolve current membership
//! and UIA grants, then return only authorized rows. These types do not
//! register a service, negotiate a feature, or authorize an operation.

use std::{collections::HashSet, fmt, marker::PhantomData, num::NonZeroU64};

use harw_types::{ContentDigest, NodeId, TenantId};
use serde::{Deserialize, Deserializer, Serialize, de};

use crate::MediaRef;

mod activity_wire;
mod cycle_start;
pub use cycle_start::{
    AssistantCycleOffer, AssistantCyclePreview, AssistantCycleStartReply, AssistantCycleStartState,
};
mod work_driver_activity;
pub use work_driver_activity::{
    AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
    MAX_ASSISTANT_WORK_DRIVER_REFERENCE_BYTES,
};
mod history_wire;
mod inbox;
pub use inbox::{
    AssistantInboxReply, AssistantInboxRequest, MAX_ASSISTANT_INBOX_MESSAGE_BYTES,
    MAX_INBOX_AVATAR_BYTES, MAX_INBOX_AVATAR_EDGE, presentation_initials,
};
mod operator_routes;
pub use operator_routes::{AssistantOperatorRoute, AssistantRouteInput, AssistantRouteStatus};
mod permissions;
pub use permissions::{AssistantPermissionsReply, AssistantPermissionsRequest};
mod learning;
mod setup;
pub use learning::{
    ASSISTANT_LEARNING_MAX_ROWS, AssistantLearningAction, AssistantLearningField,
    AssistantLearningProposal, AssistantLearningReply, AssistantLearningRequest,
    AssistantLearningResult, AssistantLearningScope, AssistantLearningValue,
};
mod memory;
pub use memory::{
    ASSISTANT_MEMORY_BYTES, ASSISTANT_MEMORY_CANDIDATE_PAGE, ASSISTANT_MEMORY_CANDIDATE_RECEIPTS,
    ASSISTANT_MEMORY_CANDIDATES, ASSISTANT_MEMORY_PAGE, ASSISTANT_MEMORY_RELEASE_SECONDS,
    ASSISTANT_MEMORY_REVIEW_NAMES, ASSISTANT_SHARED_MEMORY_GRANTS, ASSISTANT_SHARED_MEMORY_RECORDS,
    ASSISTANT_SHARED_MEMORY_SPACES, AssistantConversationClass, AssistantMemoryAccess,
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
    AssistantMemoryTranscript, AssistantSharedMemoryAction, AssistantSharedMemoryAssistant,
    AssistantSharedMemoryGrant, AssistantSharedMemoryPurpose, AssistantSharedMemoryRecord,
    AssistantSharedMemoryResult, AssistantSharedMemoryRight, AssistantSharedMemorySpace,
    AssistantSharedMemoryState, AssistantTranscriptResidence,
};
mod outreach;
pub use outreach::{
    ASSISTANT_OUTREACH_MAX_CONTACTS, ASSISTANT_OUTREACH_PAUSE_HOURS,
    ASSISTANT_OUTREACH_REVIEW_SECS, AssistantOutreachAction, AssistantOutreachChange,
    AssistantOutreachContact, AssistantOutreachReply, AssistantOutreachRequest,
    AssistantOutreachResult,
};
mod planning;
pub use planning::{
    ASSISTANT_GOAL_CRITERIA, ASSISTANT_GOAL_DEPENDENCIES, ASSISTANT_PLANNING_PAGE,
    ASSISTANT_PLANNING_REVIEW_SECS, ASSISTANT_PLANNING_TEXT_BYTES, AssistantGoalDetails,
    AssistantGoalDraftState, AssistantGoalPriority, AssistantGoalRow, AssistantPlanRow,
    AssistantPlanningAction, AssistantPlanningChange, AssistantPlanningReply,
    AssistantPlanningRequest, AssistantPlanningResult, AssistantTaskRow,
};
mod project;
pub use project::{
    AssistantProjectAction, AssistantProjectRefusal, AssistantProjectReply,
    AssistantProjectRequest, AssistantProjectResult, AssistantProjectRow,
};
mod scheduling;
mod workbench;
pub use scheduling::{
    ASSISTANT_REMINDER_BYTES, ASSISTANT_SCHEDULING_PAGE, ASSISTANT_SCHEDULING_REVIEW_SECS,
    AssistantScheduleChange, AssistantSchedulingAction, AssistantSchedulingReply,
    AssistantSchedulingRequest, AssistantSchedulingResult,
};
pub use setup::{
    AssistantSetupExpiry, AssistantSetupExtendedHealth, AssistantSetupHandoff,
    AssistantSetupHealth, AssistantSetupHealthAction, AssistantSetupHealthCheck,
    AssistantSetupHealthReason, AssistantSetupHealthRow, AssistantSetupHealthState,
    AssistantSetupPlanState, AssistantSetupProposal, AssistantSetupReply, AssistantSetupRequest,
    AssistantSetupStep, AssistantSetupStepAction, AssistantSetupStepId, AssistantSetupStepReason,
    AssistantSetupStepState, AssistantSetupStepTarget, AssistantSetupSteps, AssistantSetupTopology,
    MAX_ASSISTANT_SETUP_HEALTH_ROWS, MAX_ASSISTANT_SETUP_STEPS,
};
pub use workbench::{
    ASSISTANT_NOTE_BYTES, ASSISTANT_WORKBENCH_PAGE, AssistantNoteAuthor, AssistantNoteRow,
    AssistantScheduleKind, AssistantScheduleRow, AssistantScheduleStatus, AssistantWorkbenchAction,
    AssistantWorkbenchReply, AssistantWorkbenchRequest, AssistantWorkbenchResult,
};
mod lifecycle;
mod persona_revision;
pub use lifecycle::{
    AssistantLifecycleAction, AssistantLifecycleChange, AssistantLifecycleReply,
    AssistantLifecycleRequest,
};
mod settings;
pub use settings::{
    AssistantModelChoice, AssistantSettingsChange, AssistantSettingsReply,
    AssistantSettingsRequest, MAX_ASSISTANT_MODEL_CHOICES,
};
mod fact_suggestion;
pub use fact_suggestion::{AssistantFactSuggestion, assistant_fact_name};
mod note_suggestion;
mod receipt_wire;
pub use note_suggestion::AssistantNoteSuggestion;
mod submit_wire;
mod work_reference;
pub use activity_wire::{
    AssistantCycleResult, AssistantJobState, AssistantJobStatusReply, AssistantJobStatusRequest,
};
pub use history_wire::{
    AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryPart,
    AssistantHistoryPartRequest, AssistantHistoryRecordedAt, AssistantHistoryRequest,
    AssistantHistoryRole, AssistantHistoryToken, AssistantObservedHistoryPage,
    AssistantRecordedItem, MAX_ASSISTANT_HISTORY_MESSAGE_BYTES,
    MAX_ASSISTANT_HISTORY_PAGE_MESSAGES, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
};
pub use persona_revision::{AssistantPersonaRevisionReply, AssistantPersonaRevisionRequest};
pub use receipt_wire::{
    AssistantHistoricalReceiptWitness, AssistantSubmitStatus, AssistantSubmitStatusReply,
    AssistantSubmitStatusRequest,
};
pub use submit_wire::{
    AssistantSubmitCancelReply, AssistantSubmitCancelRequest, AssistantSubmitOutcome,
    AssistantSubmitProof, AssistantSubmitReply, AssistantSubmitRequest,
    MAX_ASSISTANT_SUBMIT_MESSAGE_BYTES, MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
    is_personal_author_item_id, is_personal_interaction_item_id, personal_author_item_id,
    personal_interaction_item_id,
};
pub use work_reference::{AssistantOwnerWorkReference, MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES};
mod approvals;
pub use approvals::{
    ASSISTANT_APPROVAL_NOTE_BYTES, ASSISTANT_APPROVAL_QUESTION_BYTES,
    ASSISTANT_APPROVAL_SCOPE_BYTES, ASSISTANT_APPROVALS_PAGE, ASSISTANT_APPROVALS_PAGE_TEXT_BYTES,
    AssistantApprovalDecision, AssistantApprovalEffect, AssistantApprovalKind,
    AssistantApprovalLocalReason, AssistantApprovalRow, AssistantApprovalState,
    AssistantApprovalsAction, AssistantApprovalsReply, AssistantApprovalsRequest,
    AssistantApprovalsResult,
};
mod attachments;
pub use attachments::{
    ASSISTANT_ATTACHMENT_TTL_SECS, AssistantAttachmentCapabilityReply,
    AssistantAttachmentCapabilityRequest, AssistantAttachmentContent, AssistantAttachmentId,
    AssistantAttachmentInfo, AssistantAttachmentMedia, AssistantAttachmentMissing,
    AssistantAttachmentPutAction, AssistantAttachmentPutReply, AssistantAttachmentPutRequest,
    AssistantAttachmentPutState, AssistantAttachmentReadReply, AssistantAttachmentReadRequest,
    AssistantAttachmentRef, AssistantAttachmentRefusal, AssistantAttachmentSupport,
    MAX_ASSISTANT_ATTACHMENT_BYTES, MAX_ASSISTANT_ATTACHMENT_CHUNK_BYTES,
    MAX_ASSISTANT_ATTACHMENT_MESSAGE_BYTES, MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES,
    MAX_ASSISTANT_ATTACHMENTS,
};
mod automation;
pub use automation::{
    ASSISTANT_AUTOMATION_PAGE, ASSISTANT_JITTER_SECS, ASSISTANT_OCCURRENCE_PREVIEW,
    ASSISTANT_RUNS_PAGE, AssistantAutomationAccess, AssistantAutomationAction,
    AssistantAutomationChange, AssistantAutomationEdit, AssistantAutomationKind,
    AssistantAutomationReply, AssistantAutomationRequest, AssistantAutomationResult,
    AssistantAutomationRow, AssistantAutomationSource, AssistantAutomationStatus,
    AssistantAutomationTiming, AssistantEvidenceState, AssistantRecurrence, AssistantRecurrenceEnd,
    AssistantRecurrenceRule, AssistantResearchEgress, AssistantResearchFinding,
    AssistantResearchMethod, AssistantResearchReport, AssistantRunChange, AssistantRunGap,
    AssistantRunOutcome, AssistantRunRow, AssistantWeekday,
};
mod capabilities;
pub use capabilities::{
    ASSISTANT_CAPABILITIES_PAGE, AssistantCapabilitiesAction, AssistantCapabilitiesReply,
    AssistantCapabilitiesRequest, AssistantCapabilitiesResult, AssistantCapabilitySurface,
    AssistantToolAccess, AssistantToolParity, AssistantToolRow, AssistantToolUnavailable,
};
mod chat_settings;
pub use chat_settings::{
    AssistantChatBudget, AssistantChatBudgetResource, AssistantChatBudgetRow,
    AssistantChatDisclosure, AssistantChatDisclosureKind, AssistantChatRoute,
    AssistantChatSettingsAction, AssistantChatSettingsChange, AssistantChatSettingsRefusal,
    AssistantChatSettingsReply, AssistantChatSettingsRequest, AssistantChatSettingsResult,
    AssistantChatTool, AssistantChatToolClass, AssistantWorkingContext,
};
mod contact;
pub use contact::{
    ASSISTANT_CONTACT_MAX_HOURS, ASSISTANT_CONTACT_MIN_HOURS, ASSISTANT_CONTACT_OFFERS,
    ASSISTANT_CONTACT_TOPICS, AssistantContactAction, AssistantContactChange, AssistantContactKind,
    AssistantContactLookBack, AssistantContactLookBackSetting, AssistantContactMode,
    AssistantContactOffer, AssistantContactQuiet, AssistantContactReason, AssistantContactReply,
    AssistantContactRequest, AssistantContactResult, AssistantContactRule, AssistantContactSource,
    AssistantContactTarget, AssistantContactTopic, AssistantContactTopics,
    AssistantContactTopicsChange, AssistantContactView,
};
mod cooperation;
pub use cooperation::{
    ASSISTANT_BRIEF_BYTES, ASSISTANT_CONTRIBUTION_ARTIFACTS, ASSISTANT_CONTRIBUTION_CRITERIA,
    ASSISTANT_CONTRIBUTION_DEPENDENCIES, ASSISTANT_CONTRIBUTION_FINDINGS,
    ASSISTANT_COOPERATION_PAGE, ASSISTANT_COOPERATION_ROWS, ASSISTANT_GROUP_MEMBERS,
    ASSISTANT_PROPOSAL_PAGE, ASSISTANT_REQUESTS_MAX, ASSISTANT_TASK_RECIPIENTS,
    AssistantBlockedReason, AssistantCheckOutcome, AssistantComparedTask, AssistantComparisonRow,
    AssistantContribution, AssistantContributionCheck, AssistantContributionKind,
    AssistantContributionReceipt, AssistantContributionResult, AssistantContributionSpec,
    AssistantContributionState, AssistantCooperationAction, AssistantCooperationChange,
    AssistantCooperationGrant, AssistantCooperationReply, AssistantCooperationRequest,
    AssistantCooperationResult, AssistantGrantPreview, AssistantGroup, AssistantGroupBudget,
    AssistantGroupContent, AssistantGroupGoal, AssistantGroupMember, AssistantGroupRole,
    AssistantProposalGrant, AssistantRequestGrant, AssistantRequestMode, AssistantResultComparison,
    AssistantSharedItem, AssistantStepEvidence, AssistantStepProposal, AssistantTask,
    AssistantTaskOutcome, AssistantTaskRecipient, AssistantWishState, AssistantWorkGrant,
    AssistantWorkWish,
};
mod defense;
pub use defense::{
    ASSISTANT_DEFENSE_ASSIGNMENTS, ASSISTANT_DEFENSE_CHECK_SOURCES, ASSISTANT_DEFENSE_HOURS,
    ASSISTANT_DEFENSE_SCOPE_ROWS, ASSISTANT_DEFENSE_WORDING_BYTES, AssistantDefenseAction,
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
    AssistantDefenseWorkKind, AssistantDefenseWorkState, AssistantHumanAction, AssistantQuietHours,
};
mod devices;
pub use devices::{
    ASSISTANT_DEVICES_PAGE, AssistantDeviceRight, AssistantDeviceRow, AssistantDeviceState,
    AssistantDevicesAction, AssistantDevicesReply, AssistantDevicesRequest, AssistantDevicesResult,
};
mod history2;
pub use history2::{
    AssistantHistoryAttachment, AssistantHistoryV2Message, AssistantHistoryV2Page,
    AssistantHistoryV2Request, AssistantUsedTool, AssistantUsedToolKind, AssistantUsedToolOutcome,
    MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS, MAX_ASSISTANT_HISTORY_MESSAGE_TOOLS,
};
mod intents;
pub use intents::{
    ASSISTANT_INTENT_TEXT_BYTES, ASSISTANT_INTENTS_PAGE, AssistantIntentBlock, AssistantIntentBody,
    AssistantIntentCondition, AssistantIntentDecision, AssistantIntentEnd, AssistantIntentQuestion,
    AssistantIntentReceipt, AssistantIntentRepeat, AssistantIntentRow, AssistantIntentRule,
    AssistantIntentSource, AssistantIntentState, AssistantIntentTarget, AssistantIntentTargetKind,
    AssistantIntentWeekday, AssistantIntentWish, AssistantIntentsAction, AssistantIntentsReply,
    AssistantIntentsRequest, AssistantIntentsResult,
};
mod learning_control;
pub use learning_control::{
    ASSISTANT_LEARNING_ACTIVITY_PAGE, ASSISTANT_LEARNING_COPIES_PAGE,
    ASSISTANT_LEARNING_DESTINATION_NAMES, ASSISTANT_LEARNING_MAX_SLOTS,
    ASSISTANT_LEARNING_NOTE_MODE_DAYS, ASSISTANT_LEARNING_NOTES_PAGE, AssistantConversationMemory,
    AssistantLearnedField, AssistantLearnedPreference, AssistantLearnedValue,
    AssistantLearningActivityReason, AssistantLearningActivityRow, AssistantLearningActivityState,
    AssistantLearningConfidence, AssistantLearningControlAction, AssistantLearningControlChange,
    AssistantLearningControlReply, AssistantLearningControlRequest, AssistantLearningControlResult,
    AssistantLearningCopyState, AssistantLearningDestination, AssistantLearningEvidence,
    AssistantLearningFieldRow, AssistantLearningMode, AssistantLearningNote,
    AssistantLearningNoteAssertion, AssistantLearningNoteChange, AssistantLearningNoteEffect,
    AssistantLearningNoteFieldRow, AssistantLearningNoteMode, AssistantLearningNoteRefusal,
    AssistantLearningNoteSource, AssistantLearningNoteState, AssistantLearningNoteSubject,
    AssistantLearningPolicy, AssistantLearningReader, AssistantLearningRefusal,
    AssistantLearningSharedCopy, AssistantLearningSlot, AssistantLearningSlotRow,
    AssistantLearningSource, AssistantSensitivity,
};
mod notebook2;
pub use notebook2::{
    ASSISTANT_DOMAIN_REVIEW_SECS, ASSISTANT_NOTE_CHECKLIST, ASSISTANT_NOTE_LINKS,
    ASSISTANT_NOTE_RELATIONS, ASSISTANT_NOTE_SCHEDULES, ASSISTANT_NOTE_TAGS,
    ASSISTANT_NOTEBOOK2_PAGE, AssistantChecklistItem, AssistantLinkedSchedule,
    AssistantNoteContent, AssistantNoteLink, AssistantNoteLinkKind, AssistantNoteLinkRef,
    AssistantNoteLinkState, AssistantNoteRelation, AssistantNoteRelationKind, AssistantNoteTarget,
    AssistantNotebook2Action, AssistantNotebook2Change, AssistantNotebook2Edit,
    AssistantNotebook2Reply, AssistantNotebook2Request, AssistantNotebook2Result,
    AssistantNotebook2Row, AssistantScheduleChoice,
};
mod notices;
pub use notices::{
    ASSISTANT_NOTICE_TEXT_BYTES, ASSISTANT_NOTICES_PAGE, ASSISTANT_NOTICES_PAGE_TEXT_BYTES,
    AssistantNoticeKind, AssistantNoticeRow, AssistantNoticeSource, AssistantNoticesAction,
    AssistantNoticesReply, AssistantNoticesRequest, AssistantNoticesResult,
};
mod persona_editor;
pub use persona_editor::{
    ASSISTANT_PERSONA_DOCUMENT_BYTES, ASSISTANT_PERSONA_HISTORY_PAGE,
    ASSISTANT_PERSONA_UNMAPPED_BYTES, ASSISTANT_REVIEW_SECS, AssistantPersonaAge,
    AssistantPersonaAnniversary, AssistantPersonaChange, AssistantPersonaDifference,
    AssistantPersonaDocument, AssistantPersonaEdit, AssistantPersonaEditorAction,
    AssistantPersonaEditorReply, AssistantPersonaEditorRequest, AssistantPersonaEditorResult,
    AssistantPersonaField, AssistantPersonaFieldEdit, AssistantPersonaFieldRow,
    AssistantPersonaHistoryRow, AssistantPersonaInitiative, AssistantPersonaLeapDay,
    AssistantPersonaLearnedDifference, AssistantPersonaLearning, AssistantPersonaLearningMode,
    AssistantPersonaMonthDay, AssistantPersonaOrigin, AssistantPersonaRefusal,
    AssistantPersonaSource, AssistantPersonaUnmapped, AssistantPersonaValue,
};
mod policy;
pub use policy::{
    AssistantBackgroundMode, AssistantBudgetResource, AssistantPolicyAction, AssistantPolicyBudget,
    AssistantPolicyChange, AssistantPolicyDeletion, AssistantPolicyLimitSource,
    AssistantPolicyReply, AssistantPolicyRequest, AssistantPolicyResult, AssistantPolicyRetention,
    AssistantPolicySettings, AssistantPolicyStatus, AssistantPolicyUsage, AssistantPolicyView,
    AssistantResearchMode,
};
mod provisioning;
pub use provisioning::{
    ASSISTANT_DEFINITIONS_PAGE, ASSISTANT_RETIREMENT_WORK, AssistantDefinitionChoice,
    AssistantInstalledDefinition, AssistantOpenWorkDecision, AssistantOpenWorkRow,
    AssistantOpenWorkState, AssistantPolicyDifference, AssistantProvisioningAction,
    AssistantProvisioningChange, AssistantProvisioningPreview, AssistantProvisioningRefusal,
    AssistantProvisioningReply, AssistantProvisioningRequest, AssistantProvisioningResult,
    AssistantProvisioningStorage, AssistantProvisioningSubject, AssistantProvisioningTarget,
    AssistantRetirementArea, AssistantRetirementCount, AssistantRetirementInventory,
};
mod result_decision;
pub use result_decision::{
    ASSISTANT_DECISION_HISTORY, ASSISTANT_DECISION_NOTE_BYTES, ASSISTANT_DECISION_PAGE,
    AssistantComparedResult, AssistantDecidableResult, AssistantDecisionRecord,
    AssistantResultContent, AssistantResultDecision, AssistantResultDecisionAction,
    AssistantResultDecisionChange, AssistantResultDecisionReply, AssistantResultDecisionRequest,
    AssistantResultDecisionResult, AssistantResultGap, AssistantResultReference,
    AssistantResultTarget,
};
mod session_control;
pub use session_control::{
    ASSISTANT_SESSION_CONTROL_HOURS, ASSISTANT_SESSION_MESSAGES_PAGE, ASSISTANT_SESSION_SELECTION,
    ASSISTANT_SESSION_TEXT_BYTES, ASSISTANT_SESSIONS_PAGE, AssistantApprovalNotice,
    AssistantSessionAction, AssistantSessionChange, AssistantSessionControlState,
    AssistantSessionEvent, AssistantSessionGrant, AssistantSessionMessage, AssistantSessionReceipt,
    AssistantSessionReply, AssistantSessionRequest, AssistantSessionResult, AssistantSessionRight,
    AssistantSessionRow, AssistantSessionScope, AssistantSessionState,
};
mod submit2;
pub use submit2::{
    AssistantEffectiveTurn, AssistantProviderError, AssistantQueueChoice, AssistantSubmitV2Outcome,
    AssistantSubmitV2Reply, AssistantSubmitV2Request, AssistantTurnPurpose,
    AssistantTurnRestriction, MAX_ASSISTANT_PROVIDER_ERROR_CHARS,
    MAX_ASSISTANT_SUBMIT_V2_MESSAGE_BYTES, MAX_ASSISTANT_TURN_PURPOSES,
};
mod threads;
pub use threads::{
    ASSISTANT_THREADS_PAGE, AssistantThreadChange, AssistantThreadId, AssistantThreadRefusal,
    AssistantThreadRow, AssistantThreadsAction, AssistantThreadsReply, AssistantThreadsRequest,
    AssistantThreadsResult,
};
mod topics;
pub use topics::{
    ASSISTANT_TOPIC_EVIDENCE, ASSISTANT_TOPIC_EVIDENCE_PAGE, ASSISTANT_TOPIC_GAPS,
    ASSISTANT_TOPIC_HISTORY, ASSISTANT_TOPIC_HYPOTHESES, ASSISTANT_TOPIC_QUESTIONS,
    ASSISTANT_TOPIC_STOPPING, ASSISTANT_TOPICS, ASSISTANT_TOPICS_PAGE, AssistantEvidenceStance,
    AssistantHypothesis, AssistantHypothesisActor, AssistantHypothesisProposal,
    AssistantHypothesisStatus, AssistantHypothesisStep, AssistantTopic, AssistantTopicChange,
    AssistantTopicContent, AssistantTopicEdit, AssistantTopicEvidence, AssistantTopicHypothesis,
    AssistantTopicRow, AssistantTopicState, AssistantTopicsAction, AssistantTopicsReply,
    AssistantTopicsRequest, AssistantTopicsResult,
};
mod turn_live;
pub use turn_live::{
    AssistantLiveAction, AssistantLiveCursor, AssistantLiveEnd, AssistantLiveEvent,
    AssistantLiveFrame, AssistantLiveReply, AssistantLiveRequest, AssistantLiveResult,
    AssistantLiveStreamId, AssistantQueuedMessage, AssistantStopOutcome, AssistantWithdrawOutcome,
    MAX_ASSISTANT_LIVE_BATCH_EVENTS, MAX_ASSISTANT_LIVE_BATCH_TEXT_BYTES,
    MAX_ASSISTANT_LIVE_BUFFER_BYTES, MAX_ASSISTANT_LIVE_DELTA_BYTES,
    MAX_ASSISTANT_LIVE_MESSAGE_BYTES, MAX_ASSISTANT_LIVE_QUEUE, MAX_ASSISTANT_LIVE_WAIT_MS,
};
mod watches;
pub use watches::{
    ASSISTANT_MAX_WATCHES, ASSISTANT_WATCH_DECISIONS_PER_DAY, ASSISTANT_WATCH_DECISIONS_SHOWN,
    ASSISTANT_WATCH_MIN_POLL_SECS, ASSISTANT_WATCHES_PAGE, AssistantWatchChange,
    AssistantWatchDecisionKind, AssistantWatchDecisionLimits, AssistantWatchDecisionMissing,
    AssistantWatchDecisionOutcome, AssistantWatchDecisionRow, AssistantWatchDecisionsAction,
    AssistantWatchDecisionsChange, AssistantWatchDecisionsResult, AssistantWatchDecisionsStatus,
    AssistantWatchDecisionsSwitch, AssistantWatchDecisionsTerms, AssistantWatchDecisionsWait,
    AssistantWatchEvent, AssistantWatchField, AssistantWatchFreshness, AssistantWatchGap,
    AssistantWatchGapReason, AssistantWatchPredicate, AssistantWatchRefusal, AssistantWatchRow,
    AssistantWatchSource, AssistantWatchStatus, AssistantWatchesAction, AssistantWatchesReply,
    AssistantWatchesRequest, AssistantWatchesResult,
};
mod work_control;
pub use work_control::{
    ASSISTANT_WORK_INSTRUCTION_BYTES, AssistantWorkChange, AssistantWorkControlAction,
    AssistantWorkControlReply, AssistantWorkControlRequest, AssistantWorkControlResult,
    AssistantWorkControlTarget, AssistantWorkOperation, AssistantWorkOutcome, AssistantWorkReceipt,
    AssistantWorkRights,
};
mod work_list;
pub use work_list::{
    ASSISTANT_WORK_EVIDENCE, ASSISTANT_WORK_HISTORY, ASSISTANT_WORK_PAGE,
    ASSISTANT_WORK_SUMMARY_BYTES, AssistantPresence, AssistantPresenceReason,
    AssistantPresenceState, AssistantWorkAttribution, AssistantWorkCause, AssistantWorkDetail,
    AssistantWorkEvidence, AssistantWorkFilter, AssistantWorkGap, AssistantWorkKind,
    AssistantWorkListAction, AssistantWorkListReply, AssistantWorkListRequest,
    AssistantWorkListResult, AssistantWorkOpen, AssistantWorkParty, AssistantWorkPlanKind,
    AssistantWorkPlanRef, AssistantWorkResultRef, AssistantWorkRow, AssistantWorkState,
    AssistantWorkTransition, AssistantWorkUsage, AssistantWorkWaiting,
};

const MAX_INSTANCE_ID_BYTES: usize = 96;
const MAX_SCOPE_ID_BYTES: usize = 192;
const MAX_CURSOR_BYTES: usize = 256;
const MAX_DISPLAY_NAME_CHARS: usize = 80;
const MAX_DESCRIPTION_CHARS: usize = 240;
const MAX_AVATAR_BYTES: u64 = 256 * 1024;
const MAX_AVATAR_EDGE: u32 = 512;
const MAX_CAPABILITIES: usize = 11;

pub const MAX_DISCOVERY_LIMIT: u16 = 64;

/// Per open profile. Each mounted writer owns independent transcript,
/// admission and policy descriptors. The transport also bounds each page
/// separately, so a client must follow cursors even below this limit.
pub const MAX_PROFILE_ASSISTANTS: usize = 64;

/// Stable service-assigned identifier. Names and aliases are presentation.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct AssistantInstanceId(String);

impl AssistantInstanceId {
    pub fn parse(value: &str) -> Result<Self, UiaProtocolError> {
        Self::try_from(value.to_owned())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AssistantInstanceId {
    type Error = UiaProtocolError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > MAX_INSTANCE_ID_BYTES || !opaque_token(&value) {
            return Err(UiaProtocolError::InstanceId);
        }
        Ok(Self(value))
    }
}

/// Authenticated tenant-local owner scope in a server-produced reference.
/// A caller-provided value is never evidence of this binding.
#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantScope {
    pub issuer: NodeId,
    pub issuer_key_fingerprint: [u8; 32],
    pub tenant: TenantId,
    pub user_id: String,
}

impl AssistantScope {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if self.issuer_key_fingerprint == [0; 32]
            || !scope_id(self.issuer.as_str())
            || !scope_id(self.tenant.as_str())
            || !scope_id(&self.user_id)
        {
            return Err(UiaProtocolError::Scope);
        }
        Ok(())
    }
}

/// Selection and history identity, independent of presentation and route.
#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantInstanceKey {
    pub scope: AssistantScope,
    pub instance_id: AssistantInstanceId,
}

/// Pinned coordinator identity and fencing epoch, separate from Onion location.
#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorRef {
    pub node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub epoch: NonZeroU64,
}

impl CoordinatorRef {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if self.key_fingerprint == [0; 32] || !scope_id(self.node.as_str()) {
            return Err(UiaProtocolError::Coordinator);
        }
        Ok(())
    }
}

/// Exact instance and coordinator reference for subsequent authorized lookup.
#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantInstanceRef {
    pub key: AssistantInstanceKey,
    pub coordinator: CoordinatorRef,
}

impl AssistantInstanceRef {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.key.scope.validate()?;
        self.coordinator.validate()
    }
}

/// Effective immutable definition version observed for the selected instance.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefinitionRef {
    pub id: String,
    pub revision: NonZeroU64,
    pub digest: ContentDigest,
}

impl DefinitionRef {
    /// Validate the definition identifier for catalog and presentation use.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if !scope_id(&self.id) {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }
}

/// Availability of an already authorized instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAvailability {
    Available,
    Connecting,
    Offline,
}

/// Effective actions reported for this viewer, never an authorization token.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantCapability {
    Discover,
    ReadConversation,
    SendMessage,
    Configure,
    ObserveActivity,
    SteerTasks,
    DelegateTasks,
    CancelTasks,
    ManageMemory,
    ManageDevices,
    ManageTriggers,
    /// Separate permission for an explicitly negotiated persona revision read.
    ReadPersonaRevision,
    /// Independently negotiated, expiring Owner authorization for pause/resume.
    ManageLifecycle,
}

/// Last verified presentation and effective actions for one visible instance.
/// Unsupported, unconfigured and revoked selections have no presentation row.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPresentationSnapshot {
    pub instance: AssistantInstanceRef,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Authenticated retrieval must also authorize the exact referenced image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<MediaRef>,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub availability: AssistantAvailability,
    pub last_verified_unix: NonZeroU64,
    #[serde(deserialize_with = "deserialize_capabilities")]
    pub capabilities: Vec<AssistantCapability>,
    /// Viewer-scoped count, absent when the viewer cannot read the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_count: Option<u32>,
}

impl AssistantPresentationSnapshot {
    /// Check bounds and safe presentation before adopting a decoded snapshot.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        if !is_safe_display_name(&self.display_name)
            || self
                .description
                .as_deref()
                .is_some_and(|text| !safe_text(text, MAX_DESCRIPTION_CHARS))
            || self.avatar.as_ref().is_some_and(|avatar| {
                avatar.bytes() > MAX_AVATAR_BYTES
                    || avatar.width() > MAX_AVATAR_EDGE
                    || avatar.height() > MAX_AVATAR_EDGE
            })
        {
            return Err(UiaProtocolError::Presentation);
        }
        let mut seen = HashSet::new();
        if self.capabilities.iter().any(|action| !seen.insert(*action))
            || !seen.contains(&AssistantCapability::Discover)
            || (self.unread_count.is_some()
                && !seen.contains(&AssistantCapability::ReadConversation))
        {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(())
    }
}

/// Viewer-scoped continuation token. The issuing service must verify viewer,
/// grant and directory scope before resolving it. Clients treat it as opaque.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct DiscoveryCursor(String);

impl DiscoveryCursor {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DiscoveryCursor {
    type Error = UiaProtocolError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > MAX_CURSOR_BYTES || !opaque_token(&value) {
            return Err(UiaProtocolError::Cursor);
        }
        Ok(Self(value))
    }
}

/// Positive page size bounded at construction and during wire decoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u16")]
pub struct DiscoveryLimit(u16);

impl DiscoveryLimit {
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl Default for DiscoveryLimit {
    fn default() -> Self {
        Self(32)
    }
}

impl TryFrom<u16> for DiscoveryLimit {
    type Error = UiaProtocolError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        if !(1..=MAX_DISCOVERY_LIMIT).contains(&value) {
            return Err(UiaProtocolError::DiscoveryLimit);
        }
        Ok(Self(value))
    }
}

/// Discovery under the viewer's authenticated transport identity.
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<DiscoveryCursor>,
    #[serde(default)]
    pub limit: DiscoveryLimit,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryPage {
    #[serde(deserialize_with = "deserialize_entries")]
    pub entries: Vec<AssistantPresentationSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<DiscoveryCursor>,
}

fn deserialize_capabilities<'de, D>(deserializer: D) -> Result<Vec<AssistantCapability>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_rows::<_, _, MAX_CAPABILITIES>(deserializer)
}

fn deserialize_entries<'de, D>(
    deserializer: D,
) -> Result<Vec<AssistantPresentationSnapshot>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_rows::<_, _, { MAX_DISCOVERY_LIMIT as usize }>(deserializer)
}

fn deserialize_rows<'de, D, T, const LIMIT: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct BoundedRows<T, const LIMIT: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const LIMIT: usize> de::Visitor<'de> for BoundedRows<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {LIMIT} UIA entries")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut values: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::with_capacity(values.size_hint().unwrap_or_default().min(LIMIT));
            while rows.len() < LIMIT {
                let Some(row) = values.next_element()? else {
                    return Ok(rows);
                };
                rows.push(row);
            }
            if values.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many UIA entries"));
            }
            Ok(rows)
        }
    }

    deserializer.deserialize_seq(BoundedRows::<T, LIMIT>(PhantomData))
}

impl DiscoveryPage {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if self.entries.len() > usize::from(MAX_DISCOVERY_LIMIT)
            || (self.entries.is_empty() && self.next.is_some())
        {
            return Err(UiaProtocolError::Page);
        }
        let mut seen = HashSet::new();
        for entry in &self.entries {
            entry.validate()?;
            if !seen.insert(&entry.instance.key) {
                return Err(UiaProtocolError::Page);
            }
        }
        Ok(())
    }

    pub fn validate_for(&self, request: &DiscoveryRequest) -> Result<(), UiaProtocolError> {
        if self.entries.len() > usize::from(request.limit.get())
            || self
                .next
                .as_ref()
                .is_some_and(|next| request.cursor.as_ref() == Some(next))
        {
            return Err(UiaProtocolError::Page);
        }
        self.validate()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiaProtocolError {
    InstanceId,
    Scope,
    Coordinator,
    Presentation,
    Capabilities,
    Cursor,
    DiscoveryLimit,
    Page,
    Submit,
    Activity,
    OwnerWorkReference,
    Project,
}

impl fmt::Display for UiaProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InstanceId => "invalid persistent UIA instance ID",
            Self::Scope => "invalid persistent UIA owner scope",
            Self::Coordinator => "invalid persistent UIA coordinator",
            Self::Presentation => "invalid persistent UIA presentation",
            Self::Capabilities => "invalid persistent UIA capabilities",
            Self::Cursor => "invalid persistent UIA discovery cursor",
            Self::DiscoveryLimit => "invalid persistent UIA discovery limit",
            Self::Page => "invalid persistent UIA discovery page",
            Self::Submit => "invalid persistent UIA submit request or receipt",
            Self::Activity => "invalid persistent UIA job status request or reply",
            Self::OwnerWorkReference => "invalid persistent UIA owner work reference",
            Self::Project => "invalid persistent UIA project request or reply",
        })
    }
}

impl std::error::Error for UiaProtocolError {}

fn opaque_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

// An activity target is a generated ledger key. User-assigned trigger
// names and membership identifiers keep their own text contracts.
fn activity_work_id(text: &str) -> bool {
    text.len() <= MAX_SCOPE_ID_BYTES
        && !matches!(text, "" | "." | "..")
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn scope_id(text: &str) -> bool {
    text.len() <= MAX_SCOPE_ID_BYTES && safe_text(text, MAX_SCOPE_ID_BYTES)
}

/// Whether a canonical UIA name can be rendered as bounded single-line text.
/// Joiners remain available for names in scripts and emoji that need them.
#[must_use]
pub fn is_safe_display_name(name: &str) -> bool {
    safe_text(name, MAX_DISPLAY_NAME_CHARS)
        && name
            .chars()
            .any(|ch| !ch.is_whitespace() && !matches!(ch, '\u{200c}' | '\u{200d}'))
}

fn safe_text(text: &str, max_chars: usize) -> bool {
    !text.is_empty()
        && text.trim() == text
        && text.chars().count() <= max_chars
        && text.chars().all(|ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
}

#[cfg(test)]
mod tests;
