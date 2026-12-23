//! Mount points for the separate functions of the selected assistant. An
//! unavailable function is not reported to the app.

mod approvals;
mod attachments;
mod capabilities;
mod chat_settings;
mod contact;
mod defense;
mod devices;
mod learning_control;
mod live;
mod memory_profile;
mod notices;
mod persona_editor;
mod policy;
mod projects;
mod proposals;
mod provisioning;
mod remember;
mod result_decision;
mod sessions;
mod teams;
mod threads;
mod topics;
mod transcript;
mod watches;
mod work_control;
mod work_list;

use super::MobilePersonalUiaVisit;
pub use approvals::{
    MobileWorkApproval, MobileWorkApprovalDecision, MobileWorkApprovalEffect,
    MobileWorkApprovalKind, MobileWorkApprovalLocalReason, MobileWorkApprovalRequest,
    MobileWorkApprovalState, MobileWorkApprovalsCommand, MobileWorkApprovalsPage,
    MobileWorkApprovalsResult, MobileWorkApprovalsReview,
};
pub use attachments::{
    MobilePersonalUiaFile, MobilePersonalUiaFileContent, MobilePersonalUiaFileKind,
    MobilePersonalUiaFileLimits, MobilePersonalUiaFileMissing, MobilePersonalUiaFileOffer,
    MobilePersonalUiaFileRefusal, MobilePersonalUiaFileStatus, MobilePersonalUiaFileSupport,
    MobilePersonalUiaFileUpload, MobilePersonalUiaMessageFile, MobilePersonalUiaMessageFiles,
    MobilePersonalUiaSendProblem,
};
#[cfg(feature = "onion")]
pub(super) use attachments::{attachment_refs, message_files, settle_files};
pub use capabilities::{
    MobileAssistantToolAccess, MobileAssistantToolCoverage, MobileAssistantToolGroup,
    MobileAssistantToolReason, MobileAssistantToolRow, MobileAssistantToolSurface,
    MobileAssistantToolsNext, MobileAssistantToolsPage, MobileAssistantToolsResult,
};
pub use chat_settings::{
    MobileChatSettingsBudget, MobileChatSettingsBudgetRow, MobileChatSettingsChange,
    MobileChatSettingsCommand, MobileChatSettingsDisclosure, MobileChatSettingsDisclosureKind,
    MobileChatSettingsPage, MobileChatSettingsPurpose, MobileChatSettingsRefusal,
    MobileChatSettingsResource, MobileChatSettingsRestriction, MobileChatSettingsResult,
    MobileChatSettingsReview, MobileChatSettingsRoute, MobileChatSettingsWorkingContext,
    MobileChatTool, MobileChatToolClass,
};
pub use contact::{
    MobileContactChange, MobileContactCommand, MobileContactFeedback, MobileContactKind,
    MobileContactLookBack, MobileContactLookBackSetting, MobileContactMode, MobileContactOffer,
    MobileContactPage, MobileContactQuiet, MobileContactResult, MobileContactReview,
    MobileContactRule, MobileContactSource, MobileContactTopic,
};
pub use defense::{
    MobileDefenseAnswer, MobileDefenseAssignment, MobileDefenseChange, MobileDefenseCheckLimits,
    MobileDefenseCheckSource, MobileDefenseChecks, MobileDefenseChecksState, MobileDefenseCommand,
    MobileDefenseConfidence, MobileDefenseControl, MobileDefenseControlChange,
    MobileDefenseCurrentChecks, MobileDefenseDecision, MobileDefenseDecisionUse, MobileDefenseDuty,
    MobileDefenseEvidence, MobileDefenseField, MobileDefenseFieldAction, MobileDefenseFieldValue,
    MobileDefenseFinding, MobileDefenseGrant, MobileDefenseHumanAction, MobileDefenseLearnedField,
    MobileDefenseLearning, MobileDefenseLesson, MobileDefenseLessonKind, MobileDefenseLessonOrigin,
    MobileDefenseLessonSource, MobileDefenseLimits, MobileDefenseMissing, MobileDefenseObservation,
    MobileDefensePage, MobileDefensePermittedChecks, MobileDefenseProcessor, MobileDefenseQuiet,
    MobileDefenseResult, MobileDefenseReview, MobileDefenseScope, MobileDefenseSeverity,
    MobileDefenseSuggestion, MobileDefenseSuggestionState, MobileDefenseTerms, MobileDefenseWork,
    MobileDefenseWorkKind, MobileDefenseWorkState,
};
pub use devices::{
    MobilePersonalUiaDevice, MobilePersonalUiaDeviceRight, MobilePersonalUiaDeviceState,
    MobilePersonalUiaDevices, MobilePersonalUiaDevicesResult, MobilePersonalUiaDevicesReview,
};
pub use learning_control::{
    MobileLearnedField, MobileLearnedPreference, MobileLearningActivityReason,
    MobileLearningActivityRow, MobileLearningActivityState, MobileLearningChange,
    MobileLearningCommand, MobileLearningConfidence, MobileLearningCopy, MobileLearningCopyState,
    MobileLearningDestination, MobileLearningEvidence, MobileLearningFieldRow, MobileLearningMode,
    MobileLearningNote, MobileLearningNoteAction, MobileLearningNoteAssertion,
    MobileLearningNoteEffect, MobileLearningNoteField, MobileLearningNoteMode,
    MobileLearningNoteRefusal, MobileLearningNoteSource, MobileLearningNoteState,
    MobileLearningNoteSubject, MobileLearningPage, MobileLearningPolicy, MobileLearningReader,
    MobileLearningRefusal, MobileLearningResult, MobileLearningReview, MobileLearningRow,
    MobileLearningSource, MobileSensitivity,
};
#[cfg(feature = "onion")]
pub(super) use live::make_room;
pub use live::{
    MobilePersonalUiaLive, MobilePersonalUiaLiveEvent, MobilePersonalUiaLiveStatus,
    MobilePersonalUiaLiveStop, MobilePersonalUiaLiveUpdate,
};
pub use notices::{
    MobilePersonalUiaNotice, MobilePersonalUiaNoticeAlert, MobilePersonalUiaNoticeAnswer,
    MobilePersonalUiaNoticeKind, MobilePersonalUiaNoticeResult, MobilePersonalUiaNoticeReview,
    MobilePersonalUiaNoticeSource, MobilePersonalUiaNotices,
};
pub use persona_editor::{
    MobilePersonaAge, MobilePersonaAnniversary, MobilePersonaCommand, MobilePersonaDifference,
    MobilePersonaDocument, MobilePersonaEdit, MobilePersonaField, MobilePersonaInitiative,
    MobilePersonaLeapDay, MobilePersonaLearnedDifference, MobilePersonaLearnedValue,
    MobilePersonaLearningMode, MobilePersonaLearningRule, MobilePersonaMonthDay,
    MobilePersonaOrigin, MobilePersonaPage, MobilePersonaRefusal, MobilePersonaResult,
    MobilePersonaReview, MobilePersonaRevision, MobilePersonaRow, MobilePersonaSource,
    MobilePersonaUnmapped, MobilePersonaValue,
};
pub use policy::{
    MobilePolicyBudget, MobilePolicyCommand, MobilePolicyDeletion, MobilePolicyDifference,
    MobilePolicyMode, MobilePolicyPage, MobilePolicyResearch, MobilePolicyResource,
    MobilePolicyResult, MobilePolicyReview, MobilePolicySettings, MobilePolicySource,
    MobilePolicyState, MobilePolicyStepUp, MobilePolicyUsage,
};
pub use projects::{
    MobileAssistantProjectRefusal, MobileAssistantProjectRow, MobileAssistantProjectsCommand,
    MobileAssistantProjectsPage, MobileAssistantProjectsResult,
};
pub use proposals::{
    MobileProposal, MobileProposalAnswer, MobileProposalBlock, MobileProposalBody,
    MobileProposalCondition, MobileProposalDecision, MobileProposalEnd, MobileProposalList,
    MobileProposalQuestion, MobileProposalReceipt, MobileProposalRepeat, MobileProposalRequest,
    MobileProposalResult, MobileProposalReview, MobileProposalRule, MobileProposalState,
    MobileProposalTarget, MobileProposalTargetKind, MobileProposalsPage,
};
pub use provisioning::{
    MobileOpenWork, MobileOpenWorkState, MobileProvisioningAssistant, MobileProvisioningCommand,
    MobileProvisioningDefinition, MobileProvisioningPage, MobileProvisioningPolicyDifference,
    MobileProvisioningRefusal, MobileProvisioningResult, MobileProvisioningReview,
    MobileProvisioningUpdate, MobileRetirementArea, MobileRetirementCount,
    MobileRetirementInventory,
};
pub use remember::{
    MobileRememberCommand, MobileRememberDraft, MobileRememberOutcome, MobileRememberPage,
    MobileRememberReason, MobileRememberReceipt, MobileRememberReview, MobileRememberRow,
    MobileRememberSubject, MobileRememberTarget, MobileRememberTargetState, MobileRememberView,
};
pub use result_decision::{
    MobileResultDecisionAnswer, MobileResultDecisionCheck, MobileResultDecisionCommand,
    MobileResultDecisionContent, MobileResultDecisionGap, MobileResultDecisionKind,
    MobileResultDecisionOutcome, MobileResultDecisionOutput, MobileResultDecisionPage,
    MobileResultDecisionRecord, MobileResultDecisionResult, MobileResultDecisionReview,
    MobileResultDecisionRow,
};
pub use sessions::{
    MobileAssistantSessionChange, MobileAssistantSessionChat, MobileAssistantSessionMessage,
    MobileAssistantSessionOperation, MobileAssistantSessionOutcome, MobileAssistantSessionRequest,
    MobileAssistantSessionRights, MobileAssistantSessionRow, MobileAssistantSessionState,
    MobileAssistantSessionsCommand, MobileAssistantSessionsPage, MobileAssistantSessionsResult,
    MobileAssistantSessionsReview,
};
pub use teams::{
    MobileAskingDraft, MobileAskingMode, MobileAskingPermission, MobileAskingState,
    MobileBlockedReason, MobileCheckOutcome, MobileComparison, MobileComparisonRow,
    MobileContribution, MobileContributionCheck, MobileContributionDraft, MobileContributionKind,
    MobileContributionOutput, MobileContributionReceipt, MobileContributionSpec,
    MobileContributionState, MobileGrantPreview, MobileSharedResult, MobileTaskAnswer,
    MobileTaskDraft, MobileTaskRecipient, MobileTaskShare, MobileTeam, MobileTeamContent,
    MobileTeamDraft, MobileTeamEvidence, MobileTeamGoal, MobileTeamGrant, MobileTeamMember,
    MobileTeamProposal, MobileTeamRole, MobileTeamSharedItem, MobileTeamStep, MobileTeamsChange,
    MobileTeamsCommand, MobileTeamsPage, MobileTeamsResult, MobileTeamsReview, MobileTeamsSection,
    MobileWishState, MobileWorkGrantDraft, MobileWorkWish,
};
pub use threads::{
    MobileThreadChange, MobileThreadRefusal, MobileThreadRow, MobileThreadsCommand,
    MobileThreadsPage, MobileThreadsResult, MobileThreadsReview,
};
pub use topics::{
    MobileEvidenceStance, MobileEvidenceState, MobileHypothesis, MobileHypothesisActor,
    MobileHypothesisProposal, MobileHypothesisStatus, MobileHypothesisStep, MobileTopicChange,
    MobileTopicCheck, MobileTopicContent, MobileTopicDetail, MobileTopicEvidence,
    MobileTopicHypothesisDraft, MobileTopicRow, MobileTopicRun, MobileTopicState,
    MobileTopicTarget, MobileTopicsCommand, MobileTopicsPage, MobileTopicsResult,
    MobileTopicsReview,
};
pub use transcript::{
    MobilePersonalUiaTranscript, MobilePersonalUiaTranscriptConversation,
    MobilePersonalUiaTranscriptMessage, MobilePersonalUiaTranscriptStep,
};
pub use watches::{
    MobileWatchChange, MobileWatchDecisionKind, MobileWatchDecisionLimits,
    MobileWatchDecisionMissing, MobileWatchDecisionOutcome, MobileWatchDecisionRow,
    MobileWatchDecisions, MobileWatchDecisionsSwitch, MobileWatchDecisionsWait, MobileWatchEvent,
    MobileWatchField, MobileWatchFreshness, MobileWatchGap, MobileWatchGapReason,
    MobileWatchPredicate, MobileWatchRefusal, MobileWatchRow, MobileWatchSource, MobileWatchStatus,
    MobileWatchesCommand, MobileWatchesPage, MobileWatchesResult, MobileWatchesReview,
};
pub use work_control::{
    MobileWorkControlCommand, MobileWorkControlJob, MobileWorkControlOperation,
    MobileWorkControlOutcome, MobileWorkControlPage, MobileWorkControlRequest,
    MobileWorkControlResult, MobileWorkControlReview, MobileWorkControlRights,
};
pub use work_list::{
    MobilePersonalUiaPresence, MobilePersonalUiaPresenceReason, MobilePersonalUiaPresenceState,
    MobilePersonalUiaWorkAttribution, MobilePersonalUiaWorkCause, MobilePersonalUiaWorkDetail,
    MobilePersonalUiaWorkEvidence, MobilePersonalUiaWorkFilter, MobilePersonalUiaWorkGap,
    MobilePersonalUiaWorkKind, MobilePersonalUiaWorkList, MobilePersonalUiaWorkOpen,
    MobilePersonalUiaWorkParty, MobilePersonalUiaWorkPlan, MobilePersonalUiaWorkPlanKind,
    MobilePersonalUiaWorkResult, MobilePersonalUiaWorkRow, MobilePersonalUiaWorkState,
    MobilePersonalUiaWorkTransition, MobilePersonalUiaWorkUsage, MobilePersonalUiaWorkWaiting,
};

/// One separately mounted function of an assistant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaFunction {
    Live,
    Notices,
    Approvals,
    WorkList,
    WorkControl,
    Policy,
    ChatSettings,
    PersonaEditor,
    LearningControl,
    Proposals,
    Threads,
    Transcript,
    Attachments,
    Topics,
    Watches,
    Contact,
    Devices,
    MemoryProfile,
    Remember,
    ResultDecision,
    Provisioning,
    Teams,
    Defense,
    Sessions,
    Projects,
    Capabilities,
}

/// Whether the selected host offers this function now. Local state only.
type Available = fn(&MobilePersonalUiaVisit) -> bool;

/// Every function once, in the order the app shows them.
const FUNCTIONS: [(MobilePersonalUiaFunction, Available); 26] = [
    (MobilePersonalUiaFunction::Live, live::available),
    (MobilePersonalUiaFunction::Notices, notices::available),
    (MobilePersonalUiaFunction::Approvals, approvals::available),
    (MobilePersonalUiaFunction::WorkList, work_list::available),
    (
        MobilePersonalUiaFunction::WorkControl,
        work_control::available,
    ),
    (MobilePersonalUiaFunction::Policy, policy::available),
    (
        MobilePersonalUiaFunction::ChatSettings,
        chat_settings::available,
    ),
    (
        MobilePersonalUiaFunction::PersonaEditor,
        persona_editor::available,
    ),
    (
        MobilePersonalUiaFunction::LearningControl,
        learning_control::available,
    ),
    (MobilePersonalUiaFunction::Proposals, proposals::available),
    (MobilePersonalUiaFunction::Threads, threads::available),
    (MobilePersonalUiaFunction::Transcript, transcript::available),
    (
        MobilePersonalUiaFunction::Attachments,
        attachments::available,
    ),
    (MobilePersonalUiaFunction::Topics, topics::available),
    (MobilePersonalUiaFunction::Watches, watches::available),
    (MobilePersonalUiaFunction::Contact, contact::available),
    (MobilePersonalUiaFunction::Devices, devices::available),
    (
        MobilePersonalUiaFunction::MemoryProfile,
        memory_profile::available,
    ),
    (MobilePersonalUiaFunction::Remember, remember::available),
    (
        MobilePersonalUiaFunction::ResultDecision,
        result_decision::available,
    ),
    (
        MobilePersonalUiaFunction::Provisioning,
        provisioning::available,
    ),
    (MobilePersonalUiaFunction::Teams, teams::available),
    (MobilePersonalUiaFunction::Defense, defense::available),
    (MobilePersonalUiaFunction::Sessions, sessions::available),
    (MobilePersonalUiaFunction::Projects, projects::available),
    (
        MobilePersonalUiaFunction::Capabilities,
        capabilities::available,
    ),
];

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Functions the selected coordinator offers on this visit now. A retired
    /// visit offers none. This reads local state only, never the network.
    pub fn offered_functions(&self) -> Vec<MobilePersonalUiaFunction> {
        if self.presentation().is_none() {
            return Vec::new();
        }
        FUNCTIONS
            .iter()
            .filter(|(_, available)| available(self))
            .map(|(function, _)| *function)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_function_has_its_own_row_in_display_order() {
        assert!(
            FUNCTIONS
                .iter()
                .enumerate()
                .all(|(index, (function, _))| *function as usize == index)
        );
    }
}
