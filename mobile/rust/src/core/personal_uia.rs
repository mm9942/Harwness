//! Foreground reads for one selected personal UIA over its authenticated Onion lane.

use std::sync::Arc;

use crate::{MobileCore, MobileError, ServerProfile};

#[cfg(feature = "onion")]
use super::{Link, Shared, ValidatedProfile, route::OptionalOnionRoute};
#[cfg(feature = "onion")]
use harw_node_transport::LocalNode;
#[cfg(feature = "onion")]
use harw_protocol::uia::{
    AssistantAvailability, AssistantEffectiveTurn, AssistantInstanceRef, AssistantJobState,
    AssistantJobStatusReply, AssistantJobStatusRequest, AssistantSubmitOutcome,
    AssistantSubmitV2Outcome, AssistantTurnPurpose, AssistantUsedTool, AssistantUsedToolKind,
    AssistantUsedToolOutcome, DefinitionRef,
};
#[cfg(feature = "onion")]
use harw_session_remote::{
    AssistantConversationConnection, AssistantConversationV2Connection,
    AssistantReceiptRecoveryScope, AssistantSubmitIntent, AssistantSubmitReceiptHandle,
    AssistantSubmitStatus, AssistantSubmitStop, AssistantSubmitV2Intent, AssistantTurnOptions,
    ConnectCancellation,
};
#[cfg(feature = "onion")]
use std::{
    future::Future,
    num::NonZeroU64,
    sync::{Mutex, atomic::AtomicBool},
    time::Duration,
};
#[cfg(feature = "onion")]
use tokio::{runtime::Handle, time::Instant};
#[cfg(feature = "onion")]
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaAvailability {
    Available,
    Connecting,
    Offline,
}

#[cfg(feature = "onion")]
impl From<AssistantAvailability> for MobilePersonalUiaAvailability {
    fn from(value: AssistantAvailability) -> Self {
        match value {
            AssistantAvailability::Available => Self::Available,
            AssistantAvailability::Connecting => Self::Connecting,
            AssistantAvailability::Offline => Self::Offline,
        }
    }
}

/// One visible choice. Only a fresh visit can authorize the selected instance.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaChoice {
    pub display_name: String,
    pub instance_id: String,
    pub availability: MobilePersonalUiaAvailability,
    pub selection: Arc<MobilePersonalUiaSelection>,
}

#[cfg(feature = "onion")]
mod discovery;
mod document;
#[cfg(feature = "onion")]
mod history;
mod management;
#[cfg(feature = "onion")]
mod persona_revision;
mod reviews;
mod settings;
mod setup;
mod slots;
pub use reviews::{
    MobileAutomationChange, MobileAutomationEnd, MobileAutomationKind, MobileAutomationResearch,
    MobileAutomationRow, MobileAutomationRule, MobileAutomationSource, MobileAutomationStatus,
    MobileAutomationStep, MobileAutomationTiming, MobileAutomationView, MobileGoalDetails,
    MobileGoalDraftState, MobileGoalInput, MobileGoalPriority, MobileLearningProposal,
    MobileLearningScope, MobileLearningValue, MobileMemoryAccess, MobileMemoryDisclosure,
    MobileMemoryGrantProposal, MobileMemoryGrantRight, MobileMemoryGrantRow,
    MobileMemoryGrantState, MobileMemoryHeldRight, MobileMemoryLearning, MobileMemoryMessage,
    MobileMemoryPick, MobileMemoryPickStatus, MobileMemoryPicks, MobileMemoryPreset,
    MobileMemoryProcessor, MobileMemoryProfile, MobileMemoryProfileChoice,
    MobileMemoryProfileScope, MobileMemoryProfileSource, MobileMemoryReleaseProcessor,
    MobileMemoryReleaseRow, MobileMemoryReleases, MobileMemoryRetention, MobileMemoryRight,
    MobileMemoryRow, MobileMemorySettingsRow, MobileMemorySource, MobileMemorySourceKind,
    MobileMemorySourceResidence, MobileMemoryTranscriptResidence, MobileOutreachChange,
    MobileOutreachContact, MobilePersonalUiaOwnerCommand, MobilePersonalUiaOwnerPage,
    MobilePersonalUiaOwnerResult, MobilePersonalUiaOwnerReview, MobilePlanningItem,
    MobilePlanningSummary, MobileReviewedSchedule, MobileRunNowState, MobileScheduleChange,
    MobileSharedMemoryGrant, MobileSharedMemoryPurpose, MobileSharedMemoryRecipient,
    MobileSharedMemoryRecord, MobileSharedMemoryRight, MobileSharedMemorySpace,
    MobileSharedMemoryState, MobileWeekday,
};
mod workbench;
pub use setup::{
    MobilePersonalUiaSetup, MobilePersonalUiaSetupExpiry, MobilePersonalUiaSetupExtendedHealth,
    MobilePersonalUiaSetupHealth, MobilePersonalUiaSetupHealthCheck,
    MobilePersonalUiaSetupHealthReason, MobilePersonalUiaSetupHealthRow,
    MobilePersonalUiaSetupHealthState, MobilePersonalUiaSetupOperation,
    MobilePersonalUiaSetupPlanState, MobilePersonalUiaSetupProposal, MobilePersonalUiaSetupStep,
    MobilePersonalUiaSetupStepAction, MobilePersonalUiaSetupStepId,
    MobilePersonalUiaSetupStepReason, MobilePersonalUiaSetupStepState,
    MobilePersonalUiaSetupStepTarget, MobilePersonalUiaSetupSteps, MobilePersonalUiaSetupTopology,
};
pub use slots::{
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
    MobileBlockedReason, MobileChatSettingsBudget, MobileChatSettingsBudgetRow,
    MobileChatSettingsChange, MobileChatSettingsCommand, MobileChatSettingsDisclosure,
    MobileChatSettingsDisclosureKind, MobileChatSettingsPage, MobileChatSettingsPurpose,
    MobileChatSettingsRefusal, MobileChatSettingsResource, MobileChatSettingsRestriction,
    MobileChatSettingsResult, MobileChatSettingsReview, MobileChatSettingsRoute,
    MobileChatSettingsWorkingContext, MobileChatTool, MobileChatToolClass, MobileCheckOutcome,
    MobileComparison, MobileComparisonRow, MobileContactChange, MobileContactCommand,
    MobileContactFeedback, MobileContactKind, MobileContactLookBack, MobileContactLookBackSetting,
    MobileContactMode, MobileContactOffer, MobileContactPage, MobileContactQuiet,
    MobileContactResult, MobileContactReview, MobileContactRule, MobileContactSource,
    MobileContactTopic, MobileContribution, MobileContributionCheck, MobileContributionDraft,
    MobileContributionKind, MobileContributionOutput, MobileContributionReceipt,
    MobileContributionSpec, MobileContributionState, MobileDefenseAnswer, MobileDefenseAssignment,
    MobileDefenseChange, MobileDefenseCheckLimits, MobileDefenseCheckSource, MobileDefenseChecks,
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
    MobileGrantPreview, MobileHypothesis, MobileHypothesisActor, MobileHypothesisProposal,
    MobileHypothesisStatus, MobileHypothesisStep, MobileLearnedField, MobileLearnedPreference,
    MobileLearningActivityReason, MobileLearningActivityRow, MobileLearningActivityState,
    MobileLearningChange, MobileLearningCommand, MobileLearningConfidence, MobileLearningCopy,
    MobileLearningCopyState, MobileLearningDestination, MobileLearningEvidence,
    MobileLearningFieldRow, MobileLearningMode, MobileLearningNote, MobileLearningNoteAction,
    MobileLearningNoteAssertion, MobileLearningNoteEffect, MobileLearningNoteField,
    MobileLearningNoteMode, MobileLearningNoteRefusal, MobileLearningNoteSource,
    MobileLearningNoteState, MobileLearningNoteSubject, MobileLearningPage, MobileLearningPolicy,
    MobileLearningReader, MobileLearningRefusal, MobileLearningResult, MobileLearningReview,
    MobileLearningRow, MobileLearningSource, MobileOpenWork, MobileOpenWorkState, MobilePersonaAge,
    MobilePersonaAnniversary, MobilePersonaCommand, MobilePersonaDifference, MobilePersonaDocument,
    MobilePersonaEdit, MobilePersonaField, MobilePersonaInitiative, MobilePersonaLeapDay,
    MobilePersonaLearnedDifference, MobilePersonaLearnedValue, MobilePersonaLearningMode,
    MobilePersonaLearningRule, MobilePersonaMonthDay, MobilePersonaOrigin, MobilePersonaPage,
    MobilePersonaRefusal, MobilePersonaResult, MobilePersonaReview, MobilePersonaRevision,
    MobilePersonaRow, MobilePersonaSource, MobilePersonaUnmapped, MobilePersonaValue,
    MobilePersonalUiaDevice, MobilePersonalUiaDeviceRight, MobilePersonalUiaDeviceState,
    MobilePersonalUiaDevices, MobilePersonalUiaDevicesResult, MobilePersonalUiaDevicesReview,
    MobilePersonalUiaFile, MobilePersonalUiaFileContent, MobilePersonalUiaFileKind,
    MobilePersonalUiaFileLimits, MobilePersonalUiaFileMissing, MobilePersonalUiaFileOffer,
    MobilePersonalUiaFileRefusal, MobilePersonalUiaFileStatus, MobilePersonalUiaFileSupport,
    MobilePersonalUiaFileUpload, MobilePersonalUiaFunction, MobilePersonalUiaLive,
    MobilePersonalUiaLiveEvent, MobilePersonalUiaLiveStatus, MobilePersonalUiaLiveStop,
    MobilePersonalUiaLiveUpdate, MobilePersonalUiaMessageFile, MobilePersonalUiaMessageFiles,
    MobilePersonalUiaNotice, MobilePersonalUiaNoticeAlert, MobilePersonalUiaNoticeAnswer,
    MobilePersonalUiaNoticeKind, MobilePersonalUiaNoticeResult, MobilePersonalUiaNoticeReview,
    MobilePersonalUiaNoticeSource, MobilePersonalUiaNotices, MobilePersonalUiaPresence,
    MobilePersonalUiaPresenceReason, MobilePersonalUiaPresenceState, MobilePersonalUiaSendProblem,
    MobilePersonalUiaTranscript, MobilePersonalUiaTranscriptConversation,
    MobilePersonalUiaTranscriptMessage, MobilePersonalUiaTranscriptStep,
    MobilePersonalUiaWorkAttribution, MobilePersonalUiaWorkCause, MobilePersonalUiaWorkDetail,
    MobilePersonalUiaWorkEvidence, MobilePersonalUiaWorkFilter, MobilePersonalUiaWorkGap,
    MobilePersonalUiaWorkKind, MobilePersonalUiaWorkList, MobilePersonalUiaWorkOpen,
    MobilePersonalUiaWorkParty, MobilePersonalUiaWorkPlan, MobilePersonalUiaWorkPlanKind,
    MobilePersonalUiaWorkResult, MobilePersonalUiaWorkRow, MobilePersonalUiaWorkState,
    MobilePersonalUiaWorkTransition, MobilePersonalUiaWorkUsage, MobilePersonalUiaWorkWaiting,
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
    MobileRetirementCount, MobileRetirementInventory, MobileSensitivity, MobileSharedResult,
    MobileTaskAnswer, MobileTaskDraft, MobileTaskRecipient, MobileTaskShare, MobileTeam,
    MobileTeamContent, MobileTeamDraft, MobileTeamEvidence, MobileTeamGoal, MobileTeamGrant,
    MobileTeamMember, MobileTeamProposal, MobileTeamRole, MobileTeamSharedItem, MobileTeamStep,
    MobileTeamsChange, MobileTeamsCommand, MobileTeamsPage, MobileTeamsResult, MobileTeamsReview,
    MobileTeamsSection, MobileThreadChange, MobileThreadRefusal, MobileThreadRow,
    MobileThreadsCommand, MobileThreadsPage, MobileThreadsResult, MobileThreadsReview,
    MobileTopicChange, MobileTopicCheck, MobileTopicContent, MobileTopicDetail,
    MobileTopicEvidence, MobileTopicHypothesisDraft, MobileTopicRow, MobileTopicRun,
    MobileTopicState, MobileTopicTarget, MobileTopicsCommand, MobileTopicsPage, MobileTopicsResult,
    MobileTopicsReview, MobileWatchChange, MobileWatchDecisionKind, MobileWatchDecisionLimits,
    MobileWatchDecisionMissing, MobileWatchDecisionOutcome, MobileWatchDecisionRow,
    MobileWatchDecisions, MobileWatchDecisionsSwitch, MobileWatchDecisionsWait, MobileWatchEvent,
    MobileWatchField, MobileWatchFreshness, MobileWatchGap, MobileWatchGapReason,
    MobileWatchPredicate, MobileWatchRefusal, MobileWatchRow, MobileWatchSource, MobileWatchStatus,
    MobileWatchesCommand, MobileWatchesPage, MobileWatchesResult, MobileWatchesReview,
    MobileWishState, MobileWorkApproval, MobileWorkApprovalDecision, MobileWorkApprovalEffect,
    MobileWorkApprovalKind, MobileWorkApprovalLocalReason, MobileWorkApprovalRequest,
    MobileWorkApprovalState, MobileWorkApprovalsCommand, MobileWorkApprovalsPage,
    MobileWorkApprovalsResult, MobileWorkApprovalsReview, MobileWorkControlCommand,
    MobileWorkControlJob, MobileWorkControlOperation, MobileWorkControlOutcome,
    MobileWorkControlPage, MobileWorkControlRequest, MobileWorkControlResult,
    MobileWorkControlReview, MobileWorkControlRights, MobileWorkGrantDraft, MobileWorkWish,
};
pub use workbench::{
    MobilePersonalUiaChecklistItem, MobilePersonalUiaFullNote, MobilePersonalUiaNote,
    MobilePersonalUiaNoteChange, MobilePersonalUiaNoteContent, MobilePersonalUiaNoteHold,
    MobilePersonalUiaNoteLink, MobilePersonalUiaNoteLinkKind, MobilePersonalUiaNoteLinkState,
    MobilePersonalUiaNoteRelation, MobilePersonalUiaNoteSchedule,
    MobilePersonalUiaNoteScheduleChoice, MobilePersonalUiaNoteScheduleKind,
    MobilePersonalUiaNoteScheduleStatus, MobilePersonalUiaNoteTarget,
    MobilePersonalUiaNoteTargetKind, MobilePersonalUiaNoteTopic, MobilePersonalUiaRun,
    MobilePersonalUiaRunChange, MobilePersonalUiaRunGap, MobilePersonalUiaRunOutcome,
    MobilePersonalUiaRunReport, MobilePersonalUiaSchedule, MobilePersonalUiaScheduleKind,
    MobilePersonalUiaScheduleStatus, MobilePersonalUiaWorkbench, MobilePersonalUiaWorkbenchCommand,
    MobilePersonalUiaWorkbenchResult, MobilePersonalUiaWorkbenchReview,
};
mod inbox;
pub use inbox::{MobilePersonalUiaAlert, MobilePersonalUiaInbox, MobilePersonalUiaInboxReview};
pub use management::{
    MobilePersonalUiaCapability, MobilePersonalUiaLifecycle, MobilePersonalUiaLifecycleReview,
    MobilePersonalUiaPermissions,
};
pub use settings::{
    MobilePersonalUiaModelChoice, MobilePersonalUiaSettings, MobilePersonalUiaSettingsReview,
    MobilePersonalUiaSettingsStatus,
};

/// Conservative server-side remaining lifetime. Kotlin measures elapsed
/// time from before the call, including dial, delivery and local suspension.
#[cfg(feature = "onion")]
fn valid_interval(checked: jiff::Timestamp, expires: jiff::Timestamp) -> u64 {
    u64::try_from(
        expires
            .as_millisecond()
            .saturating_sub(checked.as_millisecond()),
    )
    .unwrap_or_default()
    .saturating_sub(1)
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaPresentation {
    pub display_name: String,
    pub availability: MobilePersonalUiaAvailability,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaMessageRole {
    User,
    Assistant,
}

/// The source of a tool that a reply used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileUsedToolKind {
    Peer,
    Investigation,
    Status,
    Sessions,
    Web,
    Work,
    Proposals,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileUsedToolOutcome {
    Done,
    Refused,
    /// Something may have happened.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileUsedTool {
    pub tool: MobileUsedToolKind,
    pub outcome: MobileUsedToolOutcome,
}

#[cfg(feature = "onion")]
impl From<AssistantUsedTool> for MobileUsedTool {
    fn from(used: AssistantUsedTool) -> Self {
        Self {
            tool: match used.tool {
                AssistantUsedToolKind::Peer => MobileUsedToolKind::Peer,
                AssistantUsedToolKind::Investigation => MobileUsedToolKind::Investigation,
                AssistantUsedToolKind::Status => MobileUsedToolKind::Status,
                AssistantUsedToolKind::Sessions => MobileUsedToolKind::Sessions,
                AssistantUsedToolKind::Web => MobileUsedToolKind::Web,
                AssistantUsedToolKind::Work => MobileUsedToolKind::Work,
                AssistantUsedToolKind::Proposals => MobileUsedToolKind::Proposals,
            },
            outcome: match used.outcome {
                AssistantUsedToolOutcome::Done => MobileUsedToolOutcome::Done,
                AssistantUsedToolOutcome::Refused => MobileUsedToolOutcome::Refused,
                AssistantUsedToolOutcome::Unknown => MobileUsedToolOutcome::Unknown,
            },
        }
    }
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaMessage {
    pub role: MobilePersonalUiaMessageRole,
    pub text: String,
    pub truncated: bool,
    /// Single-use local handle for this message on the current page and visit.
    pub continuation: Option<String>,
    /// Display only. Never infer a user turn or a work grant from this marker.
    #[uniffi(default = false)]
    pub assistant_initiated: bool,
    /// Set only for the exact reverified target of an Android notification.
    #[uniffi(default = false)]
    pub linked_alert: bool,
    /// Original commit instant from the authenticated history, if supported.
    #[uniffi(default = None)]
    pub recorded_at: Option<String>,
    /// Random local selector, usable only while this complete item remains visible.
    #[uniffi(default = None)]
    pub note_selector: Option<String>,
    /// The files of this message. Absent without files or on an older server.
    #[uniffi(default = None)]
    pub files: Option<Arc<MobilePersonalUiaMessageFiles>>,
    /// None means unknown, not that no tool was used.
    #[uniffi(default = None)]
    pub tools: Option<Vec<MobileUsedTool>>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaHistoryPage {
    pub messages: Vec<MobilePersonalUiaMessage>,
    pub has_older: bool,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaConversationPage {
    pub history: MobilePersonalUiaHistoryPage,
    pub can_submit: bool,
    /// The connection of this page can apply a purpose and a restriction.
    #[uniffi(default = false)]
    pub choice_supported: bool,
}

/// What the host reported as applied to one reply. It may be less than chosen.
#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaAppliedTurn {
    pub purposes: Vec<MobileChatSettingsPurpose>,
    pub restriction: Option<MobileChatSettingsRestriction>,
}

#[cfg(feature = "onion")]
impl From<AssistantEffectiveTurn> for MobilePersonalUiaAppliedTurn {
    fn from(turn: AssistantEffectiveTurn) -> Self {
        Self {
            purposes: turn.purposes.into_iter().map(Into::into).collect(),
            restriction: turn.restriction.map(Into::into),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaSubmitResult {
    Confirmed,
    RefreshRequired,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaReceiptStatus {
    Unknown,
    UserCommitted,
    Completed,
}

/// In-memory receipt of one explicit submit. The exact source and request ID stay in Rust.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaReceipt {
    #[cfg(feature = "onion")]
    profile: ServerProfile,
    #[cfg(feature = "onion")]
    expected: AssistantInstanceRef,
    #[cfg(feature = "onion")]
    config_revision: NonZeroU64,
    #[cfg(feature = "onion")]
    definition: DefinitionRef,
    #[cfg(feature = "onion")]
    handle: AssistantSubmitReceiptHandle,
    #[cfg(feature = "onion")]
    cycle: Option<cycle::Origin>,
    /// The named conversation of this message. None is the main conversation.
    #[cfg(feature = "onion")]
    thread: Option<harw_types::ThreadId>,
}

#[uniffi::export]
impl MobilePersonalUiaReceipt {
    pub fn is_recoverable(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.handle.is_recoverable()
        }
        #[cfg(not(feature = "onion"))]
        {
            false
        }
    }

    pub fn has_owner_work_reference(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.handle.has_owner_work_reference()
        }
        #[cfg(not(feature = "onion"))]
        {
            false
        }
    }

    pub fn purge(&self) {
        #[cfg(feature = "onion")]
        {
            self.handle.purge();
            if let Some(origin) = &self.cycle {
                origin.purge(self);
            }
        }
    }
}

/// One prepared message of the version whose page it answers.
#[cfg(feature = "onion")]
enum SubmitIntent {
    First(AssistantSubmitIntent),
    Second(AssistantSubmitV2Intent),
}

#[cfg(feature = "onion")]
impl SubmitIntent {
    fn receipt_handle(&self) -> AssistantSubmitReceiptHandle {
        match self {
            Self::First(intent) => intent.receipt_handle(),
            Self::Second(intent) => intent.receipt_handle(),
        }
    }
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaPendingSend {
    receipt: Arc<MobilePersonalUiaReceipt>,
    #[cfg(feature = "onion")]
    reader: Arc<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    send: Mutex<Option<(history::Sender, SubmitIntent)>>,
    /// Set only by the confirmed reply of the second version.
    #[cfg(feature = "onion")]
    applied: Arc<Mutex<Option<MobilePersonalUiaAppliedTurn>>>,
    #[cfg(feature = "onion")]
    files: Vec<Arc<MobilePersonalUiaFile>>,
    /// Set only by a definite refusal.
    #[cfg(feature = "onion")]
    problem: Arc<Mutex<Option<MobilePersonalUiaSendProblem>>>,
    #[cfg(feature = "onion")]
    stop: AssistantSubmitStop,
    /// The carrier of this message can pass a stop on.
    #[cfg(feature = "onion")]
    stoppable: bool,
    /// Cancelled when the submission is over, on every way out.
    #[cfg(feature = "onion")]
    done: CancellationToken,
}

#[uniffi::export]
impl MobilePersonalUiaPendingSend {
    pub fn receipt(&self) -> Arc<MobilePersonalUiaReceipt> {
        Arc::clone(&self.receipt)
    }

    /// Discard transient message text if no submit has taken it yet.
    pub fn discard_before_dispatch(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.send
                .lock()
                .is_ok_and(|mut pending| pending.take().is_some())
        }
        #[cfg(not(feature = "onion"))]
        {
            false
        }
    }

    pub async fn submit(&self) -> Result<MobilePersonalUiaSubmitResult, MobileError> {
        #[cfg(feature = "onion")]
        {
            let pending = self
                .send
                .lock()
                .map_err(|_| unavailable())?
                .take()
                .ok_or_else(unavailable)?;
            let stop = self.stop.clone();
            let done = self.done.clone().drop_guard();
            let applied = Arc::clone(&self.applied);
            let files = self.files.clone();
            let problem = Arc::clone(&self.problem);
            // Allow the existing single foreground attempt to resolve its receipt.
            self.reader
                .run_with_budget(
                    Duration::from_secs(4 * 60 + 5),
                    move |_, _, cancellation| async move {
                        let _done = done;
                        let confirmed = match pending {
                            (history::Sender::First(mut lane), SubmitIntent::First(intent)) => {
                                let outcome = lane
                                    .connection
                                    .submit_prepared_with_stop(intent, &stop, &cancellation)
                                    .await;
                                matches!(outcome, Ok(AssistantSubmitOutcome::Completed { .. }))
                            }
                            (history::Sender::Second(mut lane), SubmitIntent::Second(intent)) => {
                                let outcome = lane
                                    .connection
                                    .submit_prepared(intent, &stop, &cancellation)
                                    .await;
                                if let Ok(outcome) = &outcome {
                                    let found = slots::settle_files(&files, outcome);
                                    if let Ok(mut problem) = problem.lock() {
                                        *problem = found;
                                    }
                                }
                                if let Ok(AssistantSubmitV2Outcome::Completed { turn, .. }) =
                                    outcome
                                {
                                    if let Ok(mut applied) = applied.lock() {
                                        *applied = Some(turn.into());
                                    }
                                    true
                                } else {
                                    false
                                }
                            }
                            // Never send a message on the other version.
                            _ => false,
                        };
                        Ok(if confirmed {
                            MobilePersonalUiaSubmitResult::Confirmed
                        } else {
                            MobilePersonalUiaSubmitResult::RefreshRequired
                        })
                    },
                )
                .await
        }
        #[cfg(not(feature = "onion"))]
        Err(unavailable())
    }

    /// Why this message was definitely not answered. `None` claims nothing.
    pub fn problem(&self) -> Option<MobilePersonalUiaSendProblem> {
        #[cfg(feature = "onion")]
        {
            self.problem.lock().ok().and_then(|problem| problem.clone())
        }
        #[cfg(not(feature = "onion"))]
        None
    }

    /// What the host applied to the confirmed reply. `None` says nothing about
    /// the choice: there is no confirmed reply or no report.
    pub fn applied_turn(&self) -> Option<MobilePersonalUiaAppliedTurn> {
        #[cfg(feature = "onion")]
        {
            self.applied.lock().ok().and_then(|turn| turn.clone())
        }
        #[cfg(not(feature = "onion"))]
        None
    }

    /// Whether `stop` can end this message. Offer it only then.
    pub fn stop_supported(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.stoppable
        }
        #[cfg(not(feature = "onion"))]
        false
    }

    /// Stop this message on the user's request, before or during its submit.
    /// `true`: no reply was committed. `false` claims nothing; read the history.
    pub async fn stop(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            if !self.stoppable {
                return false;
            }
            self.discard_before_dispatch() || request_stop(&self.stop, &self.done).await
        }
        #[cfg(not(feature = "onion"))]
        false
    }
}

/// Asks a dispatched submission to stop and waits for its answer, at most
/// until the submission is over.
#[cfg(feature = "onion")]
async fn request_stop(stop: &AssistantSubmitStop, done: &CancellationToken) -> bool {
    stop.request();
    tokio::select! {
        biased;
        stopped = stop.outcome() => stopped,
        () = done.cancelled() => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaActivityState {
    Pending,
    Ready,
    Running,
    Blocked,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    OutcomeUnknown,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaActivityKind {
    IntentCycle,
    WorkDriver,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaActivityStatus {
    pub kind: MobilePersonalUiaActivityKind,
    pub state: MobilePersonalUiaActivityState,
    pub updated_at: String,
    pub verified_criteria: Option<u32>,
    pub requires_owner_acceptance: bool,
    /// Opaque local deduplication key for one independently verified cycle result.
    /// This is neither an approval nor an activity selector.
    pub completion_notice_id: Option<String>,
    pub work_driver: Option<MobilePersonalUiaWorkDriverObservation>,
}

/// Redacted correlation for a verified WorkDriver status.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaWorkDriverObservation {
    pub display_code: String,
    pub job_revision: u64,
    pub attempt_epoch: Option<u64>,
}

/// The original job identifier and admission stay in the verified read path.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaActivityReference {
    #[cfg(feature = "onion")]
    profile: ServerProfile,
    #[cfg(feature = "onion")]
    activity: activity::ScopedActivity,
}

#[cfg(feature = "onion")]
mod activity;

mod cycle;
pub use cycle::{MobilePersonalUiaCyclePreview, MobilePersonalUiaCycleStartResult};

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaActivityRefresh {
    pub reference: Arc<MobilePersonalUiaActivityReference>,
    pub status: MobilePersonalUiaActivityStatus,
}

/// A verified reference from import or discovery. It carries no grant or cached presentation.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaSelection {
    #[cfg(feature = "onion")]
    profile: ServerProfile,
    #[cfg(feature = "onion")]
    expected: AssistantInstanceRef,
    #[cfg(feature = "onion")]
    config_revision: NonZeroU64,
    #[cfg(feature = "onion")]
    definition: DefinitionRef,
    #[cfg(feature = "onion")]
    recovery_source: harw_types::ContentDigest,
    #[cfg(feature = "onion")]
    recovery_device: harw_types::ContentDigest,
    // Picker rows belong to one primary connection. Only an independently
    // reopened visit may produce a durable selection.
    #[cfg(feature = "onion")]
    discovery_link: Option<std::sync::Weak<Link>>,
}

#[uniffi::export]
impl MobilePersonalUiaSelection {
    pub fn same_instance(&self, other: Arc<MobilePersonalUiaSelection>) -> bool {
        #[cfg(feature = "onion")]
        {
            self.profile == other.profile && self.expected.key == other.expected.key
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = other;
            false
        }
    }

    pub fn same_reference(&self, other: Arc<MobilePersonalUiaSelection>) -> bool {
        #[cfg(feature = "onion")]
        {
            self.profile == other.profile
                && self.expected == other.expected
                && self.config_revision == other.config_revision
                && self.definition == other.definition
                && self.recovery_source == other.recovery_source
                && self.recovery_device == other.recovery_device
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = other;
            false
        }
    }

    /// The same configuration across a coordinator restart may keep its
    /// read-only activity reference for a fresh, explicit verification.
    pub fn same_configuration(&self, other: Arc<MobilePersonalUiaSelection>) -> bool {
        #[cfg(feature = "onion")]
        {
            self.profile == other.profile
                && self.expected.key == other.expected.key
                && self.expected.coordinator.node == other.expected.coordinator.node
                && self.expected.coordinator.key_fingerprint
                    == other.expected.coordinator.key_fingerprint
                && self.config_revision == other.config_revision
                && self.definition == other.definition
                && self.recovery_source == other.recovery_source
                && self.recovery_device == other.recovery_device
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = other;
            false
        }
    }
}

/// One verified foreground selection. Its reference and opaque history
/// continuation stay in Rust for the lifetime of the authenticated visit.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaVisit {
    #[cfg(feature = "onion")]
    reader: Arc<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    presentation: MobilePersonalUiaPresentation,
    #[cfg(feature = "onion")]
    verified_presentation: harw_protocol::uia::AssistantPresentationSnapshot,
    #[cfg(feature = "onion")]
    visible_notes: Mutex<Option<Arc<history::VisibleNotes>>>,
    #[cfg(feature = "onion")]
    config_revision: NonZeroU64,
    #[cfg(feature = "onion")]
    definition: DefinitionRef,
    #[cfg(feature = "onion")]
    recovery_scope: AssistantReceiptRecoveryScope,
    #[cfg(feature = "onion")]
    history: Arc<Mutex<Option<history::HistoryLane>>>,
    /// The server refused the second conversation version during this visit.
    #[cfg(feature = "onion")]
    first_version: Arc<AtomicBool>,
    #[cfg(feature = "onion")]
    cycle: Arc<Mutex<cycle::Slot>>,
    #[cfg(feature = "onion")]
    inbox_page: Mutex<Option<Arc<harw_types::ItemId>>>,
}

// A cursor or a one-use proof can outlive the operation that obtained it.
// Drop the transport before making its device slot available again.
#[cfg(feature = "onion")]
struct PersonalUiaCarrier<T> {
    connection: T,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

#[cfg(feature = "onion")]
impl<T> PersonalUiaCarrier<T> {
    async fn open<E>(
        shared: &Shared,
        current: impl FnOnce() -> bool,
        dial: impl Future<Output = Result<T, E>>,
    ) -> Result<Self, MobileError> {
        Self::open_classified(shared, current, dial, |_| unavailable()).await
    }

    async fn open_classified<E, Failure>(
        shared: &Shared,
        current: impl FnOnce() -> bool,
        dial: impl Future<Output = Result<T, E>>,
        classify: impl FnOnce(E) -> Failure,
    ) -> Result<Self, Failure>
    where
        Failure: From<MobileError>,
    {
        // Match the listener's two Assistant channels per device. The
        // operation lanes bound waiters, and run_on owns the original deadline
        // and cancellation. Do not start a dial before capacity is available.
        let slots = shared
            .personal_uia_carriers
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)));
        let mut waiting = std::pin::pin!(Arc::clone(slots).acquire_owned());
        let slot = tokio::select! {
            biased;
            slot = &mut waiting => slot,
            // Queued first, so the live view that gives way cannot take the
            // free slot again.
            () = async { slots::make_room() } => waiting.await,
        }
        .map_err(|_| unavailable())?;
        if !current() {
            return Err(MobileError::Disconnected.into());
        }
        let connection = dial.await.map_err(classify)?;
        Ok(Self {
            connection,
            _slot: slot,
        })
    }
}

#[cfg(feature = "onion")]
impl<T> std::ops::Deref for PersonalUiaCarrier<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.connection
    }
}

#[cfg(feature = "onion")]
impl<T> std::ops::DerefMut for PersonalUiaCarrier<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.connection
    }
}

#[cfg(feature = "onion")]
type ConversationLane = PersonalUiaCarrier<AssistantConversationConnection>;

#[cfg(feature = "onion")]
type ChoiceLane = PersonalUiaCarrier<AssistantConversationV2Connection>;

#[cfg(feature = "onion")]
// Discovery is pinned to a coordinator before any instance has been chosen.
// All other operations still require an exact instance reference.
struct PersonalUiaReader<Expected = AssistantInstanceRef> {
    shared: Arc<Shared>,
    link: Arc<Link>,
    profile: ValidatedProfile,
    route: OptionalOnionRoute,
    local: LocalNode,
    expected: Expected,
    runtime: Handle,
    stop: ConnectCancellation,
}

#[cfg(any(test, feature = "onion"))]
const MAX_SELECTION_BYTES: usize = 4096;

mod recovery;
pub use recovery::MobilePersonalUiaRecovery;

#[uniffi::export]
impl MobileCore {
    /// List authorized choices on the active profile. Reopen the chosen
    /// native selection to read its current presentation independently.
    pub async fn discover_personal_uias(
        &self,
        expected_profile: ServerProfile,
    ) -> Result<Vec<MobilePersonalUiaChoice>, MobileError> {
        #[cfg(feature = "onion")]
        {
            discovery::read(self, expected_profile).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = expected_profile;
            Err(unavailable())
        }
    }

    /// Verify a directory choice on the same live link. A new coordinator
    /// or configuration requires a fresh list and a new explicit choice.
    pub async fn open_discovered_personal_uia_visit(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        #[cfg(feature = "onion")]
        {
            if expected_profile != selection.profile
                || recovery::device_digest(&self.local) != selection.recovery_device
            {
                return Err(unavailable());
            }
            let source = selection.discovery_link.as_ref().ok_or_else(unavailable)?;
            let reader = self.personal_uia_reader(expected_profile, selection.expected.clone())?;
            if !source.ptr_eq(&Arc::downgrade(&reader.link)) {
                return Err(MobileError::Disconnected);
            }
            let visit =
                Self::read_personal_uia_visit(reader, PersonalUiaLane::Conversation).await?;
            let current = visit.selection().ok_or(MobileError::Disconnected)?;
            if !current.same_reference(selection) {
                return Err(unavailable());
            }
            Ok(visit)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            Err(unavailable())
        }
    }

    /// A one-shot presentation read for callers that do not need a history visit.
    pub async fn read_personal_uia_presentation(
        &self,
        expected_profile: ServerProfile,
        selection: Vec<u8>,
    ) -> Result<MobilePersonalUiaPresentation, MobileError> {
        self.open_personal_uia_visit(expected_profile, selection)
            .await?
            .presentation()
            .ok_or(MobileError::Disconnected)
    }

    /// Manually verify the status of an earlier attempt with the original authenticated source.
    pub async fn read_personal_uia_receipt(
        &self,
        expected_profile: ServerProfile,
        receipt: Arc<MobilePersonalUiaReceipt>,
    ) -> Result<MobilePersonalUiaReceiptStatus, MobileError> {
        #[cfg(feature = "onion")]
        {
            if receipt.profile != expected_profile || !receipt.is_recoverable() {
                return Err(unavailable());
            }
            let reader = self
                .personal_uia_reader(expected_profile, receipt.expected.clone())
                .inspect_err(|error| {
                    if matches!(
                        error,
                        MobileError::InvalidProfile { .. } | MobileError::Revoked
                    ) {
                        receipt.purge();
                    }
                })?;
            reader
                .run(move |reader, deadline, cancellation| async move {
                    let connection = reader
                        .carrier(reader.shared.dialer.connect_assistant_submit_status(
                            &reader.route,
                            &reader.profile,
                            &reader.local,
                            deadline,
                            &cancellation,
                        ))
                        .await?;
                    if !reader.current() {
                        return Err(MobileError::Disconnected);
                    }
                    let status = connection
                        .lookup_receipt(
                            &reader.expected,
                            receipt.config_revision,
                            &receipt.handle,
                            &cancellation,
                        )
                        .await
                        .map_err(|_| unavailable())?;
                    Ok(match status {
                        AssistantSubmitStatus::Unknown => MobilePersonalUiaReceiptStatus::Unknown,
                        AssistantSubmitStatus::UserCommitted { .. } => {
                            MobilePersonalUiaReceiptStatus::UserCommitted
                        }
                        AssistantSubmitStatus::Completed { .. } => {
                            MobilePersonalUiaReceiptStatus::Completed
                        }
                    })
                })
                .await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, receipt);
            Err(unavailable())
        }
    }

    /// One explicitly requested export after checking the original completed pair on its pinned source.
    pub async fn export_personal_uia_work_reference(
        &self,
        expected_profile: ServerProfile,
        receipt: Arc<MobilePersonalUiaReceipt>,
    ) -> Result<Vec<u8>, MobileError> {
        #[cfg(feature = "onion")]
        {
            if expected_profile != receipt.profile || !receipt.has_owner_work_reference() {
                return Err(unavailable());
            }
            let reader = self.personal_uia_reader(expected_profile, receipt.expected.clone())?;
            reader
                .run(move |reader, deadline, cancellation| async move {
                    let connection = reader
                        .carrier(reader.shared.dialer.connect_assistant_submit_status(
                            &reader.route,
                            &reader.profile,
                            &reader.local,
                            deadline,
                            &cancellation,
                        ))
                        .await?;
                    if !reader.current() {
                        return Err(MobileError::Disconnected);
                    }
                    let status = connection
                        .lookup_receipt(
                            &reader.expected,
                            receipt.config_revision,
                            &receipt.handle,
                            &cancellation,
                        )
                        .await
                        .map_err(|_| unavailable())?;
                    if !matches!(status, AssistantSubmitStatus::Completed { .. })
                        || !reader.current()
                    {
                        return Err(unavailable());
                    }
                    let reference = receipt
                        .handle
                        .export_owner_work_reference()
                        .map_err(|_| unavailable())?;
                    reference.encode_document().map_err(|_| unavailable())
                })
                .await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, receipt);
            Err(unavailable())
        }
    }

    pub async fn read_personal_uia_activity(
        &self,
        expected_profile: ServerProfile,
        reference: Arc<MobilePersonalUiaActivityReference>,
    ) -> Result<MobilePersonalUiaActivityStatus, MobileError> {
        #[cfg(feature = "onion")]
        {
            if expected_profile != reference.profile {
                return Err(unavailable());
            }
            let visit = self
                .open_personal_uia_ref_on(
                    expected_profile,
                    reference.activity.instance().clone(),
                    PersonalUiaLane::Activity,
                )
                .await?;
            visit.read_activity(reference).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, reference);
            Err(unavailable())
        }
    }

    /// Explicitly reauthorize the original job after the same pinned coordinator restarts.
    pub async fn refresh_personal_uia_activity(
        &self,
        expected_profile: ServerProfile,
        reference: Arc<MobilePersonalUiaActivityReference>,
    ) -> Result<MobilePersonalUiaActivityRefresh, MobileError> {
        #[cfg(feature = "onion")]
        {
            if expected_profile != reference.profile {
                return Err(unavailable());
            }
            let epoch = self.shared.state().active()?.backend.host_epoch();
            let expected = refresh_personal_instance(reference.activity.instance(), epoch)?;
            // The common verified path checks the current saved profile, live pin and
            // freshly authenticated exact instance, prior to the separate activity read.
            let visit = self
                .open_personal_uia_ref_on(
                    expected_profile,
                    expected.clone(),
                    PersonalUiaLane::Activity,
                )
                .await?;
            if visit.config_revision != reference.activity.config_revision() {
                return Err(unavailable());
            }
            let refreshed = Arc::new(MobilePersonalUiaActivityReference {
                profile: reference.profile.clone(),
                activity: reference.activity.with_instance(expected)?,
            });
            let status = visit.read_activity(Arc::clone(&refreshed)).await?;
            Ok(MobilePersonalUiaActivityRefresh {
                reference: refreshed,
                status,
            })
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, reference);
            Err(unavailable())
        }
    }

    /// Check the exact requested selection over its own read-only transport.
    pub async fn open_personal_uia_visit(
        &self,
        expected_profile: ServerProfile,
        selection: Vec<u8>,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        #[cfg(feature = "onion")]
        {
            let expected = parse_selection(&selection)?;
            self.open_personal_uia_ref(expected_profile, expected).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            Err(unavailable())
        }
    }

    /// Reopen a prior approved reference only over an independently authenticated current carrier.
    pub async fn reopen_personal_uia_visit(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        #[cfg(feature = "onion")]
        {
            self.reopen_personal_uia_ref_on(
                expected_profile,
                selection,
                PersonalUiaLane::Conversation,
            )
            .await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            Err(unavailable())
        }
    }

    /// Authenticate an imported job reference without reserving the chat reader.
    pub async fn reopen_personal_uia_activity_visit(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        #[cfg(feature = "onion")]
        {
            self.reopen_personal_uia_ref_on(expected_profile, selection, PersonalUiaLane::Activity)
                .await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            Err(unavailable())
        }
    }
}

#[cfg(feature = "onion")]
impl MobileCore {
    async fn reopen_personal_uia_ref_on(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
        lane: PersonalUiaLane,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        if selection.discovery_link.is_some()
            || expected_profile != selection.profile
            || recovery::device_digest(&self.local) != selection.recovery_device
        {
            return Err(unavailable());
        }
        let epoch = self.shared.state().active()?.backend.host_epoch();
        let expected = refresh_personal_instance(&selection.expected, epoch)?;
        let visit = self
            .open_personal_uia_ref_on(expected_profile, expected, lane)
            .await?;
        if !visit.reader.current()
            || visit.recovery_scope.binding_digest() != selection.recovery_source
            || visit.config_revision < selection.config_revision
            || (visit.config_revision == selection.config_revision
                && visit.definition != selection.definition)
        {
            return Err(unavailable());
        }
        Ok(visit)
    }

    async fn open_personal_uia_ref(
        &self,
        expected_profile: ServerProfile,
        expected: AssistantInstanceRef,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        self.open_personal_uia_ref_on(expected_profile, expected, PersonalUiaLane::Conversation)
            .await
    }

    async fn open_personal_uia_ref_on(
        &self,
        expected_profile: ServerProfile,
        expected: AssistantInstanceRef,
        lane: PersonalUiaLane,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        let reader = self.personal_uia_reader(expected_profile, expected)?;
        Self::read_personal_uia_visit(reader, lane).await
    }

    async fn read_personal_uia_visit(
        reader: Arc<PersonalUiaReader>,
        lane: PersonalUiaLane,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        let (snapshot, recovery_scope) = reader
            .run_on(
                lane,
                Duration::from_secs(45),
                |reader, deadline, cancellation| async move {
                    let connection = reader
                        .carrier(reader.shared.dialer.connect_assistant_presentation(
                            &reader.route,
                            &reader.profile,
                            &reader.local,
                            deadline,
                            &cancellation,
                        ))
                        .await?;
                    if !reader.current() {
                        return Err(MobileError::Disconnected);
                    }
                    let snapshot = connection
                        .presentation(&reader.expected, &cancellation)
                        .await
                        .map_err(|_| unavailable())?;
                    if snapshot.instance != reader.expected {
                        return Err(unavailable());
                    }
                    let recovery_scope = connection
                        .receipt_recovery_scope()
                        .map_err(|_| unavailable())?;
                    Ok((snapshot, recovery_scope))
                },
            )
            .await?;
        Ok(Arc::new(MobilePersonalUiaVisit {
            reader,
            verified_presentation: snapshot.clone(),
            visible_notes: Mutex::default(),
            presentation: MobilePersonalUiaPresentation {
                display_name: snapshot.display_name,
                availability: snapshot.availability.into(),
            },
            config_revision: snapshot.config_revision,
            definition: snapshot.definition,
            recovery_scope,
            history: Arc::default(),
            first_version: Arc::default(),
            cycle: Arc::default(),
            inbox_page: Mutex::default(),
        }))
    }

    fn personal_uia_reader(
        &self,
        expected_profile: ServerProfile,
        expected: AssistantInstanceRef,
    ) -> Result<Arc<PersonalUiaReader>, MobileError> {
        self.personal_uia_reader_for(expected_profile, |node, fingerprint, epoch| {
            require_personal_uia_target(&expected, node, fingerprint, epoch)?;
            Ok(expected)
        })
    }

    fn personal_uia_reader_for<Expected>(
        &self,
        expected_profile: ServerProfile,
        bind: impl FnOnce(&harw_types::NodeId, [u8; 32], u64) -> Result<Expected, MobileError>,
    ) -> Result<Arc<PersonalUiaReader<Expected>>, MobileError> {
        let (link, profile) = {
            let state = self.shared.state();
            let link = state.active()?;
            let profile = state
                .profile
                .as_ref()
                .filter(|profile| profile.profile == expected_profile)
                .ok_or(MobileError::Disconnected)?;
            if state.route != Some(crate::ConnectionRoute::Onion) || profile.onion.is_none() {
                return Err(unavailable());
            }
            (link, profile.clone())
        };
        let fingerprint = super::route::profile_key(&profile).map_err(|_| unavailable())?;
        let expected = bind(
            &profile.expected_node,
            fingerprint,
            link.backend.host_epoch(),
        )?;
        let route = self
            .shared
            .dialer
            .auxiliary_onion_route(&profile)
            .map_err(|_| unavailable())?;
        let stop = link.stop.child_token();
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(unavailable)?
            .handle()
            .clone();
        Ok(Arc::new(PersonalUiaReader {
            shared: Arc::clone(&self.shared),
            link,
            profile,
            route,
            local: self.local.clone(),
            expected,
            runtime,
            stop,
        }))
    }
}

#[cfg(feature = "onion")]
fn require_personal_uia_target(
    expected: &AssistantInstanceRef,
    node: &harw_types::NodeId,
    fingerprint: [u8; 32],
    epoch: u64,
) -> Result<(), MobileError> {
    if &expected.coordinator.node != node
        || expected.coordinator.key_fingerprint != fingerprint
        || epoch < expected.coordinator.epoch.get()
    {
        return Err(MobileError::InvalidProfile {
            detail: "Personal UIA selection does not match the current pinned server".into(),
        });
    }
    if epoch > expected.coordinator.epoch.get() {
        // A genuine forward epoch requires explicit reauthorization. It
        // must not enter the invalid-profile path that purges old receipts.
        return Err(MobileError::Session {
            detail: "Verify the saved Personal UIA selection again".into(),
        });
    }
    Ok(())
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Local presentation held only for the current foreground visit.
    pub fn presentation(&self) -> Option<MobilePersonalUiaPresentation> {
        #[cfg(feature = "onion")]
        if self.reader.current() {
            return Some(self.presentation.clone());
        }
        None
    }

    /// Read the Persona revision once for this exact displayed name and selection.
    /// The installed Persona has revision zero. Never cache or infer a revision.
    pub async fn persona_revision(&self) -> Result<u64, MobileError> {
        #[cfg(feature = "onion")]
        {
            persona_revision::read(self).await
        }
        #[cfg(not(feature = "onion"))]
        Err(unavailable())
    }

    /// Expose a durable reference only from a successfully verified visit.
    pub fn selection(&self) -> Option<Arc<MobilePersonalUiaSelection>> {
        #[cfg(feature = "onion")]
        if self.reader.current() {
            return Some(Arc::new(MobilePersonalUiaSelection {
                profile: self.reader.profile.profile.clone(),
                expected: self.reader.expected.clone(),
                config_revision: self.config_revision,
                definition: self.definition.clone(),
                recovery_source: self.recovery_scope.binding_digest(),
                recovery_device: recovery::device_digest(&self.reader.local),
                discovery_link: None,
            }));
        }
        None
    }

    /// Parse an owner-supplied exact reference. It has no authority until read by the host.
    pub fn import_activity(
        &self,
        document: Vec<u8>,
    ) -> Result<Arc<MobilePersonalUiaActivityReference>, MobileError> {
        #[cfg(feature = "onion")]
        {
            if !self.reader.current() {
                return Err(MobileError::Disconnected);
            }
            let activity = activity::ScopedActivity::decode(&document)?;
            if activity.instance() != &self.reader.expected
                || activity.config_revision() != self.config_revision
            {
                return Err(unavailable());
            }
            Ok(Arc::new(MobilePersonalUiaActivityReference {
                profile: self.reader.profile.profile.clone(),
                activity,
            }))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = document;
            Err(unavailable())
        }
    }

    /// One explicit read of the original job on the current authorized instance.
    pub async fn read_activity(
        &self,
        reference: Arc<MobilePersonalUiaActivityReference>,
    ) -> Result<MobilePersonalUiaActivityStatus, MobileError> {
        #[cfg(feature = "onion")]
        {
            if reference.profile != self.reader.profile.profile
                || reference.activity.instance() != &self.reader.expected
                || reference.activity.config_revision() != self.config_revision
            {
                return Err(unavailable());
            }
            reference
                .activity
                .check_binding(|| self.activity_binding())?;
            self.reader
                .run_on(
                    PersonalUiaLane::Activity,
                    Duration::from_secs(45),
                    move |reader, deadline, cancellation| async move {
                        reference
                            .activity
                            .read(&reader, deadline, &cancellation)
                            .await
                    },
                )
                .await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = reference;
            Err(unavailable())
        }
    }

    /// Read one bounded page. Older pages use only the continuation stored on
    /// this exact history connection. A failed page never replays elsewhere.
    pub async fn history(&self, older: bool) -> Result<MobilePersonalUiaHistoryPage, MobileError> {
        #[cfg(feature = "onion")]
        {
            Ok(self.read_page(older, false).await?.history)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = older;
            Err(unavailable())
        }
    }

    /// Opt in to history plus submission on a separate negotiated carrier.
    /// Moving to an older page leaves no usable composer proof locally.
    pub async fn conversation(
        &self,
        older: bool,
    ) -> Result<MobilePersonalUiaConversationPage, MobileError> {
        #[cfg(feature = "onion")]
        {
            self.read_page(older, true).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = older;
            Err(unavailable())
        }
    }

    /// Read one more section on the exact carrier of the selected page.
    /// This never opens a connection, retries a read or refreshes a submit proof.
    pub async fn history_part(
        &self,
        continuation: String,
        interactive: bool,
    ) -> Result<MobilePersonalUiaMessage, MobileError> {
        #[cfg(feature = "onion")]
        {
            self.read_part(continuation, interactive).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (continuation, interactive);
            Err(unavailable())
        }
    }

    /// Local liveness and submit proof; actual authority is rechecked by the coordinator.
    pub fn can_submit(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.reader.current()
                && self
                    .history
                    .lock()
                    .is_ok_and(|state| state.as_ref().is_some_and(history::HistoryLane::can_submit))
        }
        #[cfg(not(feature = "onion"))]
        false
    }

    /// Prepare one message and its opaque receipt before starting network I/O.
    pub fn prepare_submit(
        &self,
        text: String,
    ) -> Result<Arc<MobilePersonalUiaPendingSend>, MobileError> {
        self.prepare_submit_with(text, None, None)
    }

    /// Like `prepare_submit`, with the owner's purpose and restriction for this
    /// one message. A connection that cannot carry them refuses, and the page
    /// keeps its proof. Nothing is sent without its choice.
    pub fn prepare_submit_with(
        &self,
        text: String,
        purpose: Option<MobileChatSettingsPurpose>,
        restriction: Option<MobileChatSettingsRestriction>,
    ) -> Result<Arc<MobilePersonalUiaPendingSend>, MobileError> {
        self.prepare_submit_with_files(text, purpose, restriction, Vec::new())
    }

    /// Like `prepare_submit_with`, with files that `upload_file` has finished.
    /// A connection that cannot carry them refuses, and the page keeps its
    /// proof.
    pub fn prepare_submit_with_files(
        &self,
        text: String,
        purpose: Option<MobileChatSettingsPurpose>,
        restriction: Option<MobileChatSettingsRestriction>,
        files: Vec<Arc<MobilePersonalUiaFile>>,
    ) -> Result<Arc<MobilePersonalUiaPendingSend>, MobileError> {
        #[cfg(feature = "onion")]
        {
            let purpose = purpose.map(AssistantTurnPurpose::from);
            // The host never applies the others, so do not claim to ask for them.
            if purpose.is_some_and(|purpose| !purpose.selectable()) {
                return Err(unavailable());
            }
            if !self.reader.current() {
                return Err(MobileError::Disconnected);
            }
            let attachments = slots::attachment_refs(&files, &self.reader.expected.key)?;
            self.invalidate_inbox_page();
            self.invalidate_note_page();
            // Do not change the message between preview validation and dispatch.
            let _slot = PersonalUiaLane::Conversation.acquire(&self.reader.shared)?;
            let mut history = self.history.lock().map_err(|_| unavailable())?;
            let lane = history.as_ref().ok_or_else(unavailable)?;
            let thread = lane.thread().cloned();
            let intent = match lane.sender()? {
                // Refuse before the page and its proof are taken.
                history::Sender::First(_)
                    if purpose.is_some()
                        || restriction.is_some()
                        || !attachments.is_empty()
                        || thread.is_some() =>
                {
                    return Err(unavailable());
                }
                history::Sender::First(connection) => SubmitIntent::First(
                    connection
                        .prepare_submit(&self.reader.expected, self.config_revision, &text)
                        .map_err(|_| unavailable())?,
                ),
                history::Sender::Second(connection) => SubmitIntent::Second(
                    connection
                        .prepare_submit(
                            &self.reader.expected,
                            self.config_revision,
                            &text,
                            AssistantTurnOptions {
                                purposes: purpose.into_iter().collect(),
                                restriction: restriction.map(Into::into),
                                attachments,
                                thread: thread.clone(),
                                ..AssistantTurnOptions::default()
                            },
                        )
                        .map_err(|_| unavailable())?,
                ),
            };
            let stoppable = lane.sender()?.can_stop_submit();
            let sender = history.take().ok_or_else(unavailable)?.into_sender()?;
            let receipt = Arc::new(MobilePersonalUiaReceipt {
                profile: self.reader.profile.profile.clone(),
                expected: self.reader.expected.clone(),
                config_revision: self.config_revision,
                definition: self.definition.clone(),
                handle: intent.receipt_handle(),
                // Only the main conversation can start a cycle.
                cycle: if thread.is_some() {
                    None
                } else {
                    self.activity_binding()
                        .ok()
                        .map(|binding| cycle::Origin::new(binding, &self.cycle))
                },
                thread,
            });
            if receipt.thread.is_none() {
                self.cycle
                    .lock()
                    .map_err(|_| unavailable())?
                    .attach_original(&receipt);
            }
            Ok(Arc::new(MobilePersonalUiaPendingSend {
                receipt,
                reader: Arc::clone(&self.reader),
                send: Mutex::new(Some((sender, intent))),
                applied: Arc::default(),
                files,
                problem: Arc::default(),
                stop: AssistantSubmitStop::new(),
                stoppable,
                done: CancellationToken::new(),
            }))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (text, purpose, restriction, files);
            Err(unavailable())
        }
    }

    /// Retire the foreground visit, dropping any idle continuation immediately.
    pub fn retire(&self) {
        #[cfg(feature = "onion")]
        {
            self.reader.stop.cancel();
            self.invalidate_inbox_page();
            self.invalidate_note_page();
            if let Ok(mut cycle) = self.cycle.lock() {
                cycle.retire();
            }
            if let Ok(mut history) = self.history.lock() {
                *history = None;
            }
        }
    }
}

impl Drop for MobilePersonalUiaVisit {
    fn drop(&mut self) {
        self.retire();
    }
}

#[cfg(feature = "onion")]
#[derive(Clone, Copy)]
enum PersonalUiaLane {
    Conversation,
    Activity,
    Alert,
}

#[cfg(feature = "onion")]
impl PersonalUiaLane {
    fn acquire(self, shared: &Shared) -> Result<tokio::sync::OwnedSemaphorePermit, MobileError> {
        let slot = match self {
            Self::Conversation => &shared.personal_uia_reader,
            Self::Activity => &shared.personal_uia_activity,
            Self::Alert => &shared.personal_uia_alert,
        };
        Arc::clone(slot.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1))))
            .try_acquire_owned()
            .map_err(|_| MobileError::Busy {
                detail: match self {
                    Self::Conversation => {
                        "A personal UIA conversation operation is already running"
                    }
                    Self::Activity => "A personal UIA activity read is already running",
                    Self::Alert => "A personal UIA alert check is already running",
                }
                .into(),
            })
    }
}

#[cfg(feature = "onion")]
impl<Expected: Send + Sync + 'static> PersonalUiaReader<Expected> {
    async fn carrier<T, E>(
        &self,
        dial: impl Future<Output = Result<T, E>>,
    ) -> Result<PersonalUiaCarrier<T>, MobileError> {
        PersonalUiaCarrier::open(&self.shared, || self.current(), dial).await
    }

    fn current(&self) -> bool {
        let state = self.shared.state();
        !self.stop.is_cancelled()
            && !self.route.lifetime.is_retired()
            && state.phase == crate::ConnectionPhase::Connected
            && state.same_link(&self.link)
            && state.route == Some(crate::ConnectionRoute::Onion)
            && state
                .profile
                .as_ref()
                .is_some_and(|active| active.profile == self.profile.profile)
    }

    async fn run<T, F, Work>(self: &Arc<Self>, operation: F) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Instant, ConnectCancellation) -> Work + Send + 'static,
        Work: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        self.run_with_budget(Duration::from_secs(45), operation)
            .await
    }

    async fn run_with_budget<T, F, Work>(
        self: &Arc<Self>,
        budget: Duration,
        operation: F,
    ) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Instant, ConnectCancellation) -> Work + Send + 'static,
        Work: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        self.run_on(PersonalUiaLane::Conversation, budget, operation)
            .await
    }

    async fn run_on<T, F, Work>(
        self: &Arc<Self>,
        lane: PersonalUiaLane,
        budget: Duration,
        operation: F,
    ) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Instant, ConnectCancellation) -> Work + Send + 'static,
        Work: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        self.run_exclusive(lane, budget, operation)
            .await
            .map(|(result, _slot)| result)
    }

    // A history caller keeps its lane until the UniFFI future takes delivery.
    // Dropping that future also drops an undelivered page and its carrier.
    async fn run_exclusive<T, F, Work>(
        self: &Arc<Self>,
        lane: PersonalUiaLane,
        budget: Duration,
        operation: F,
    ) -> Result<(T, tokio::sync::OwnedSemaphorePermit), MobileError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Instant, ConnectCancellation) -> Work + Send + 'static,
        Work: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        if !self.current() {
            return Err(MobileError::Disconnected);
        }
        let slot = lane.acquire(&self.shared)?;
        let reader = Arc::clone(self);
        let task = self.runtime.spawn(async move {
            let deadline = Instant::now() + budget;
            let cancellation = reader.stop.child_token();
            let _cancel_on_drop = cancellation.clone().drop_guard();
            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(MobileError::Disconnected),
                () = reader.route.lifetime.retired() => return Err(MobileError::Disconnected),
                () = tokio::time::sleep_until(deadline) => return Err(unavailable()),
                result = operation(Arc::clone(&reader), deadline, cancellation.clone()) => result,
            }?;
            if !reader.current() {
                return Err(MobileError::Disconnected);
            }
            Ok((result, slot))
        });
        tokio_util::task::AbortOnDropHandle::new(task)
            .await
            .map_err(|_| unavailable())?
    }
}

#[cfg(any(test, feature = "onion"))]
fn parse_selection(bytes: &[u8]) -> Result<harw_protocol::uia::AssistantInstanceRef, MobileError> {
    let invalid = || MobileError::InvalidProfile {
        detail: "Invalid personal UIA selection document".into(),
    };
    if bytes.is_empty() || bytes.len() > MAX_SELECTION_BYTES {
        return Err(invalid());
    }
    let selection: harw_protocol::uia::AssistantInstanceRef =
        serde_json::from_slice(bytes).map_err(|_| invalid())?;
    selection.validate().map_err(|_| invalid())?;
    Ok(selection)
}

#[cfg(feature = "onion")]
fn refresh_personal_instance(
    previous: &AssistantInstanceRef,
    epoch: u64,
) -> Result<AssistantInstanceRef, MobileError> {
    let next = NonZeroU64::new(epoch)
        .filter(|epoch| *epoch >= previous.coordinator.epoch)
        .ok_or_else(unavailable)?;
    let mut expected = previous.clone();
    expected.coordinator.epoch = next;
    Ok(expected)
}

#[cfg(feature = "onion")]
fn activity_status_progresses(
    previous: &AssistantJobStatusReply,
    next: &AssistantJobStatusReply,
) -> bool {
    next.follows(previous)
}

#[cfg(feature = "onion")]
fn parse_activity_reference(bytes: &[u8]) -> Result<AssistantJobStatusRequest, MobileError> {
    if bytes.is_empty() || bytes.len() > MAX_SELECTION_BYTES {
        return Err(unavailable());
    }
    let request: AssistantJobStatusRequest =
        serde_json::from_slice(bytes).map_err(|_| unavailable())?;
    request.validate().map_err(|_| unavailable())?;
    Ok(request)
}

fn unavailable() -> MobileError {
    MobileError::Denied {
        detail: "Personal UIA read unavailable".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "onion"))]
    #[tokio::test]
    async fn persona_revision_requires_an_authenticated_onion_visit() {
        let visit = MobilePersonalUiaVisit {};
        assert!(matches!(
            visit.persona_revision().await,
            Err(MobileError::Denied { .. })
        ));
    }

    #[cfg(not(feature = "onion"))]
    #[tokio::test]
    async fn a_message_cannot_be_stopped_without_onion() {
        let pending = MobilePersonalUiaPendingSend {
            receipt: Arc::new(MobilePersonalUiaReceipt {}),
        };
        assert!(!pending.stop_supported());
        assert!(!pending.stop().await);
        assert!(pending.applied_turn().is_none());
    }

    #[cfg(not(feature = "onion"))]
    #[test]
    fn a_choice_is_refused_without_onion() {
        let visit = MobilePersonalUiaVisit {};
        assert!(matches!(
            visit.prepare_submit_with(
                "hello".into(),
                Some(MobileChatSettingsPurpose::Research),
                Some(MobileChatSettingsRestriction::ReadOnly),
            ),
            Err(MobileError::Denied { .. })
        ));
    }

    #[cfg(feature = "onion")]
    #[test]
    fn the_applied_turn_shows_only_what_the_host_reported() {
        use harw_protocol::uia::AssistantTurnRestriction;

        let applied = MobilePersonalUiaAppliedTurn::from(AssistantEffectiveTurn {
            purposes: vec![AssistantTurnPurpose::Converse, AssistantTurnPurpose::Recall],
            restriction: Some(AssistantTurnRestriction::DiscussOnly),
        });
        assert_eq!(
            applied.purposes,
            [
                MobileChatSettingsPurpose::Converse,
                MobileChatSettingsPurpose::Recall
            ]
        );
        assert_eq!(
            applied.restriction,
            Some(MobileChatSettingsRestriction::DiscussOnly)
        );
        let open = MobilePersonalUiaAppliedTurn::from(AssistantEffectiveTurn {
            purposes: vec![AssistantTurnPurpose::Converse],
            restriction: None,
        });
        assert!(open.restriction.is_none());
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn a_stop_waits_for_its_submission_and_claims_nothing_after_it() {
        let stop = AssistantSubmitStop::new();
        let done = CancellationToken::new();
        let over = done.clone().drop_guard();
        let waiting = request_stop(&stop, &done);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err(),
            "a running submission has not answered yet"
        );
        // A submission that never starts drops its guard as well.
        drop(over);
        assert!(!waiting.await);
        assert!(!request_stop(&stop, &done).await);
    }

    #[test]
    fn personal_selection_accepts_exact_reference_only() -> Result<(), Box<dyn std::error::Error>> {
        let mut wire = serde_json::json!({
            "key": { "scope": {
                "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": "personal-uia" },
            "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
        });
        let parsed = parse_selection(&serde_json::to_vec(&wire)?)?;
        assert_eq!(parsed.key.instance_id.as_str(), "personal-uia");
        assert!(parse_selection(&vec![b' '; MAX_SELECTION_BYTES + 1]).is_err());
        wire["display_name"] = serde_json::Value::String("unverified".into());
        assert!(parse_selection(&serde_json::to_vec(&wire)?).is_err());
        wire.as_object_mut()
            .ok_or("test selection must be a JSON object")?
            .remove("display_name");
        wire["coordinator"]["key_fingerprint"] = serde_json::to_value(vec![0; 32])?;
        assert!(parse_selection(&serde_json::to_vec(&wire)?).is_err());
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn personal_activity_import_is_bounded_and_does_not_accept_a_displayed_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut wire = serde_json::json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "named" },
                "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
            },
            "config_revision": 1, "trigger_id": "approved-trigger", "work_id": "real-work"
        });
        let imported = parse_activity_reference(&serde_json::to_vec(&wire)?)?;
        assert_eq!(imported.work_id.as_str(), "real-work");
        wire["state"] = serde_json::Value::String("running".into());
        assert!(parse_activity_reference(&serde_json::to_vec(&wire)?).is_err());
        assert!(parse_activity_reference(&vec![b' '; MAX_SELECTION_BYTES + 1]).is_err());
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn personal_reauthorization_preserves_the_original_instance_and_rejects_old_epochs()
    -> Result<(), Box<dyn std::error::Error>> {
        let wire = serde_json::json!({
            "key": { "scope": {
                "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": "named" },
            "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 5 }
        });
        let previous = parse_selection(&serde_json::to_vec(&wire)?)?;
        let refreshed = refresh_personal_instance(&previous, 6)?;
        assert!(refreshed.key == previous.key);
        assert_eq!(
            refreshed.coordinator.node.as_str(),
            previous.coordinator.node.as_str()
        );
        assert_eq!(
            refreshed.coordinator.key_fingerprint,
            previous.coordinator.key_fingerprint
        );
        assert_eq!(refreshed.coordinator.epoch.get(), 6);
        assert!(
            require_personal_uia_target(&previous, &previous.coordinator.node, [2; 32], 5).is_ok()
        );
        // A pending receipt must survive a forward epoch change so that the
        // same exact device can still explicitly reauthorize and look it up.
        assert!(matches!(
            require_personal_uia_target(&previous, &previous.coordinator.node, [2; 32], 6),
            Err(MobileError::Session { .. }),
        ));
        for (fingerprint, epoch) in [([2; 32], 4), ([3; 32], 6)] {
            assert!(matches!(
                require_personal_uia_target(
                    &previous,
                    &previous.coordinator.node,
                    fingerprint,
                    epoch
                ),
                Err(MobileError::InvalidProfile { .. }),
            ));
        }
        assert!(refresh_personal_instance(&previous, 4).is_err());
        assert!(refresh_personal_instance(&previous, 0).is_err());
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn selected_branch_uses_the_epoch_and_configuration_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        let wire = serde_json::json!({
            "key": { "scope": {
                "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": "named" },
            "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 5 }
        });
        let expected = parse_selection(&serde_json::to_vec(&wire)?)?;
        let profile: ServerProfile = serde_json::from_value(serde_json::json!({
            "version": 1,
            "label": "fixture",
            "server_node_id": "coordinator",
            "server_public_key_hex": "fixture-pin"
        }))?;
        let saved = MobilePersonalUiaSelection {
            profile: profile.clone(),
            expected: expected.clone(),
            config_revision: NonZeroU64::MIN,
            definition: DefinitionRef {
                id: "fixture".into(),
                revision: NonZeroU64::MIN,
                digest: harw_types::ContentDigest::of(b"definition"),
            },
            recovery_source: harw_types::ContentDigest::of(b"source"),
            recovery_device: harw_types::ContentDigest::of(b"device"),
            discovery_link: None,
        };
        let selection = |expected: AssistantInstanceRef, config_revision| {
            Arc::new(MobilePersonalUiaSelection {
                profile: profile.clone(),
                expected,
                config_revision,
                definition: saved.definition.clone(),
                recovery_source: saved.recovery_source,
                recovery_device: saved.recovery_device,
                discovery_link: None,
            })
        };

        let after_reconnect = selection(expected.clone(), NonZeroU64::MIN);
        assert!(saved.same_reference(after_reconnect));
        let after_restart = selection(refresh_personal_instance(&expected, 6)?, NonZeroU64::MIN);
        assert!(saved.same_instance(Arc::clone(&after_restart)));
        assert!(saved.same_configuration(Arc::clone(&after_restart)));
        assert!(!saved.same_reference(after_restart));
        let after_model_change = selection(expected.clone(), NonZeroU64::new(2).ok_or("revision")?);
        assert!(saved.same_instance(Arc::clone(&after_model_change)));
        assert!(!saved.same_configuration(Arc::clone(&after_model_change)));
        assert!(!saved.same_reference(after_model_change));
        let mut wrong_pin = expected;
        wrong_pin.coordinator.key_fingerprint = [3; 32];
        assert!(!saved.same_configuration(selection(wrong_pin, NonZeroU64::MIN)));
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn activity_preserves_a_verified_result_across_revisions_and_reauthorization()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut wire = serde_json::json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "named" },
                "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
            },
            "config_revision": 1, "trigger_id": "approved-trigger", "work_id": "real-work",
            "job_revision": 3, "state": "completed", "updated_at": "2026-04-04T00:00:00Z",
            "result": { "attempt_epoch": 1, "sequence": 1, "verified_criteria": 2, "requires_owner_acceptance": true }
        });
        let previous: AssistantJobStatusReply = serde_json::from_value(wire.clone())?;
        wire["instance"]["coordinator"]["epoch"] = 2.into();
        assert!(activity_status_progresses(
            &previous,
            &serde_json::from_value(wire.clone())?
        ));
        wire["result"]["verified_criteria"] = 3.into();
        assert!(!activity_status_progresses(
            &previous,
            &serde_json::from_value(wire.clone())?
        ));
        wire["job_revision"] = 4.into();
        // A new coordinator can advance the record. It cannot change or
        // discard a verified result from an earlier observation.
        assert!(!activity_status_progresses(
            &previous,
            &serde_json::from_value(wire.clone())?
        ));
        wire["result"] = serde_json::Value::Null;
        assert!(!activity_status_progresses(
            &previous,
            &serde_json::from_value(wire.clone())?
        ));
        wire["result"] = serde_json::to_value(previous.result)?;
        assert!(activity_status_progresses(
            &previous,
            &serde_json::from_value(wire)?
        ));
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn activity_accepts_lease_expiry_at_the_same_revision_without_resurrection()
    -> Result<(), Box<dyn std::error::Error>> {
        let wire = serde_json::json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "named" },
                "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
            },
            "config_revision": 1, "trigger_id": "approved-trigger", "work_id": "real-work",
            "job_revision": 3, "state": "running", "updated_at": "2026-04-04T00:00:00Z"
        });
        let running: AssistantJobStatusReply = serde_json::from_value(wire)?;
        let mut unknown = running.clone();
        unknown.state = AssistantJobState::OutcomeUnknown;
        assert!(activity_status_progresses(&running, &unknown));
        assert!(activity_status_progresses(&unknown, &unknown));
        assert!(!activity_status_progresses(&unknown, &running));
        let mut completed = running;
        completed.state = AssistantJobState::Completed;
        assert!(!activity_status_progresses(&unknown, &completed));
        completed.job_revision += 1;
        assert!(activity_status_progresses(&unknown, &completed));
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn retained_conversation_and_activity_delay_receipt_before_dial()
    -> Result<(), MobileError> {
        use std::{
            cell::Cell,
            task::{Context, Poll, Waker},
        };

        let shared = Shared::default();
        let dials = Cell::new(0);
        let dial = || async {
            dials.set(dials.get() + 1);
            Ok::<_, ()>(())
        };
        let open = || PersonalUiaCarrier::open(&shared, || true, dial());
        let conversation = PersonalUiaLane::Conversation.acquire(&shared)?;
        let retained = open().await?;
        drop(conversation); // History resolved, but its cursor or proof still owns the transport.
        let activity = PersonalUiaLane::Activity.acquire(&shared)?;
        let checking = open().await?;
        let _receipt = PersonalUiaLane::Conversation.acquire(&shared)?;
        let mut lookup = Box::pin(open());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(lookup.as_mut().poll(&mut cx).is_pending());
        assert_eq!(dials.get(), 2);

        drop(checking);
        drop(activity);
        let result = lookup.as_mut().poll(&mut cx);
        assert!(matches!(result, Poll::Ready(Ok(_))));
        assert_eq!(dials.get(), 3);
        drop(result);
        drop(retained);
        let slots = shared.personal_uia_carriers.get().ok_or_else(unavailable)?;
        assert_eq!(slots.available_permits(), 2);
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn abandoned_or_stale_assistant_reads_never_dial_or_leak_slots() -> Result<(), MobileError>
    {
        use std::{
            cell::Cell,
            task::{Context, Poll, Waker},
        };

        let shared = Shared::default();
        let open =
            || PersonalUiaCarrier::open(&shared, || true, std::future::ready(Ok::<_, ()>(())));
        let one = open().await?;
        let two = open().await?;
        let mut cx = Context::from_waker(Waker::noop());
        let current = Cell::new(true);
        let dialed = Cell::new(false);
        let next = || {
            PersonalUiaCarrier::open(&shared, || current.get(), async {
                dialed.set(true);
                Ok::<_, ()>(())
            })
        };
        let mut abandoned = Box::pin(next());
        assert!(abandoned.as_mut().poll(&mut cx).is_pending());
        drop(abandoned);
        let mut stale = Box::pin(next());
        assert!(stale.as_mut().poll(&mut cx).is_pending());
        current.set(false);
        drop(one);
        assert!(matches!(
            stale.as_mut().poll(&mut cx),
            Poll::Ready(Err(MobileError::Disconnected))
        ));
        assert!(!dialed.get());
        drop(two);

        let mut failed = Box::pin(PersonalUiaCarrier::open(
            &shared,
            || true,
            std::future::pending::<Result<(), ()>>(),
        ));
        assert!(failed.as_mut().poll(&mut cx).is_pending());
        let slots = shared.personal_uia_carriers.get().ok_or_else(unavailable)?;
        assert_eq!(slots.available_permits(), 1);
        drop(failed);
        assert_eq!(slots.available_permits(), 2);
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn busy_activity_and_conversation_limit_only_their_own_operations() -> Result<(), MobileError> {
        let shared = Shared::default();
        let activity = PersonalUiaLane::Activity.acquire(&shared)?;
        let _alert = PersonalUiaLane::Alert.acquire(&shared)?;
        assert!(matches!(
            PersonalUiaLane::Alert.acquire(&shared),
            Err(MobileError::Busy { .. })
        ));
        assert!(matches!(
            PersonalUiaLane::Activity.acquire(&shared),
            Err(MobileError::Busy { .. })
        ));
        let chat = PersonalUiaLane::Conversation.acquire(&shared)?;
        assert!(matches!(
            PersonalUiaLane::Conversation.acquire(&shared),
            Err(MobileError::Busy { .. })
        ));
        drop(activity);
        let _next_activity = PersonalUiaLane::Activity.acquire(&shared)?;
        assert!(PersonalUiaLane::Conversation.acquire(&shared).is_err());
        drop(chat);
        let _next_chat = PersonalUiaLane::Conversation.acquire(&shared)?;
        Ok(())
    }
}
