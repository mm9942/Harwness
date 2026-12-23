//! Exclusive feature and method pairs on the personal Assistant carrier.

use super::{
    ASSISTANT_APPROVALS_FEATURE, ASSISTANT_AUTOMATION_FEATURE, ASSISTANT_CAPABILITIES_FEATURE,
    ASSISTANT_CHAT_SETTINGS_FEATURE, ASSISTANT_CONTACT_FEATURE, ASSISTANT_COOPERATION_FEATURE,
    ASSISTANT_DEFENSE_FEATURE, ASSISTANT_DEVICES_FEATURE, ASSISTANT_INTENTS_FEATURE,
    ASSISTANT_LEARNING_CONTROL_FEATURE, ASSISTANT_LEARNING_FEATURE, ASSISTANT_MEMORY_FEATURE,
    ASSISTANT_NOTEBOOK_FEATURE, ASSISTANT_NOTICES_FEATURE, ASSISTANT_OUTREACH_FEATURE,
    ASSISTANT_PERSONA_EDITOR_FEATURE, ASSISTANT_PLANNING_FEATURE, ASSISTANT_POLICY_FEATURE,
    ASSISTANT_PROJECT_FEATURE, ASSISTANT_PROVISIONING_FEATURE, ASSISTANT_RESULT_DECISION_FEATURE,
    ASSISTANT_SCHEDULING_FEATURE, ASSISTANT_SESSION_CONTROL_FEATURE, ASSISTANT_THREADS_FEATURE,
    ASSISTANT_TOPICS_FEATURE, ASSISTANT_WATCHES_FEATURE, ASSISTANT_WORK_CONTROL_FEATURE,
    ASSISTANT_WORK_LIST_FEATURE,
};
use crate::methods::{
    METHOD_ASSISTANT_APPROVALS, METHOD_ASSISTANT_AUTOMATION, METHOD_ASSISTANT_CAPABILITIES,
    METHOD_ASSISTANT_CHAT_SETTINGS, METHOD_ASSISTANT_CONTACT, METHOD_ASSISTANT_COOPERATION,
    METHOD_ASSISTANT_DEFENSE, METHOD_ASSISTANT_DEVICES, METHOD_ASSISTANT_INTENTS,
    METHOD_ASSISTANT_LEARNING, METHOD_ASSISTANT_LEARNING_CONTROL, METHOD_ASSISTANT_MEMORY,
    METHOD_ASSISTANT_NOTEBOOK, METHOD_ASSISTANT_NOTICES, METHOD_ASSISTANT_OUTREACH,
    METHOD_ASSISTANT_PERSONA_EDITOR, METHOD_ASSISTANT_PLANNING, METHOD_ASSISTANT_POLICY,
    METHOD_ASSISTANT_PROJECT, METHOD_ASSISTANT_PROVISIONING, METHOD_ASSISTANT_RESULT_DECISION,
    METHOD_ASSISTANT_SCHEDULING, METHOD_ASSISTANT_SESSION_CONTROL, METHOD_ASSISTANT_THREADS,
    METHOD_ASSISTANT_TOPICS, METHOD_ASSISTANT_WATCHES, METHOD_ASSISTANT_WORK_CONTROL,
    METHOD_ASSISTANT_WORK_LIST,
};

/// A separately authorized operation. No carrier may mix domains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantReview {
    Learning,
    Memory,
    Planning,
    Outreach,
    Scheduling,
    PersonaEditor,
    LearningControl,
    ChatSettings,
    Threads,
    Intents,
    Capabilities,
    Provisioning,
    Notices,
    Approvals,
    WorkList,
    WorkControl,
    Watches,
    Contact,
    Policy,
    Devices,
    Notebook2,
    Automation,
    Topics,
    ResultDecision,
    Cooperation,
    Defense,
    SessionControl,
    Project,
}

impl AssistantReview {
    pub const ALL: [Self; 28] = [
        Self::Learning,
        Self::Memory,
        Self::Planning,
        Self::Outreach,
        Self::Scheduling,
        Self::PersonaEditor,
        Self::LearningControl,
        Self::ChatSettings,
        Self::Threads,
        Self::Intents,
        Self::Capabilities,
        Self::Provisioning,
        Self::Notices,
        Self::Approvals,
        Self::WorkList,
        Self::WorkControl,
        Self::Watches,
        Self::Contact,
        Self::Policy,
        Self::Devices,
        Self::Notebook2,
        Self::Automation,
        Self::Topics,
        Self::ResultDecision,
        Self::Cooperation,
        Self::Defense,
        Self::SessionControl,
        Self::Project,
    ];

    #[must_use]
    pub fn from_feature(feature: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.feature() == feature)
    }

    #[must_use]
    pub fn from_method(method: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.method() == method)
    }

    #[must_use]
    pub const fn feature(self) -> &'static str {
        match self {
            Self::Learning => ASSISTANT_LEARNING_FEATURE,
            Self::Memory => ASSISTANT_MEMORY_FEATURE,
            Self::Planning => ASSISTANT_PLANNING_FEATURE,
            Self::Outreach => ASSISTANT_OUTREACH_FEATURE,
            Self::Scheduling => ASSISTANT_SCHEDULING_FEATURE,
            Self::PersonaEditor => ASSISTANT_PERSONA_EDITOR_FEATURE,
            Self::LearningControl => ASSISTANT_LEARNING_CONTROL_FEATURE,
            Self::ChatSettings => ASSISTANT_CHAT_SETTINGS_FEATURE,
            Self::Threads => ASSISTANT_THREADS_FEATURE,
            Self::Intents => ASSISTANT_INTENTS_FEATURE,
            Self::Capabilities => ASSISTANT_CAPABILITIES_FEATURE,
            Self::Provisioning => ASSISTANT_PROVISIONING_FEATURE,
            Self::Notices => ASSISTANT_NOTICES_FEATURE,
            Self::Approvals => ASSISTANT_APPROVALS_FEATURE,
            Self::WorkList => ASSISTANT_WORK_LIST_FEATURE,
            Self::WorkControl => ASSISTANT_WORK_CONTROL_FEATURE,
            Self::Watches => ASSISTANT_WATCHES_FEATURE,
            Self::Contact => ASSISTANT_CONTACT_FEATURE,
            Self::Policy => ASSISTANT_POLICY_FEATURE,
            Self::Devices => ASSISTANT_DEVICES_FEATURE,
            Self::Notebook2 => ASSISTANT_NOTEBOOK_FEATURE,
            Self::Automation => ASSISTANT_AUTOMATION_FEATURE,
            Self::Topics => ASSISTANT_TOPICS_FEATURE,
            Self::ResultDecision => ASSISTANT_RESULT_DECISION_FEATURE,
            Self::Cooperation => ASSISTANT_COOPERATION_FEATURE,
            Self::Defense => ASSISTANT_DEFENSE_FEATURE,
            Self::SessionControl => ASSISTANT_SESSION_CONTROL_FEATURE,
            Self::Project => ASSISTANT_PROJECT_FEATURE,
        }
    }

    #[must_use]
    pub const fn method(self) -> &'static str {
        match self {
            Self::Learning => METHOD_ASSISTANT_LEARNING,
            Self::Memory => METHOD_ASSISTANT_MEMORY,
            Self::Planning => METHOD_ASSISTANT_PLANNING,
            Self::Outreach => METHOD_ASSISTANT_OUTREACH,
            Self::Scheduling => METHOD_ASSISTANT_SCHEDULING,
            Self::PersonaEditor => METHOD_ASSISTANT_PERSONA_EDITOR,
            Self::LearningControl => METHOD_ASSISTANT_LEARNING_CONTROL,
            Self::ChatSettings => METHOD_ASSISTANT_CHAT_SETTINGS,
            Self::Threads => METHOD_ASSISTANT_THREADS,
            Self::Intents => METHOD_ASSISTANT_INTENTS,
            Self::Capabilities => METHOD_ASSISTANT_CAPABILITIES,
            Self::Provisioning => METHOD_ASSISTANT_PROVISIONING,
            Self::Notices => METHOD_ASSISTANT_NOTICES,
            Self::Approvals => METHOD_ASSISTANT_APPROVALS,
            Self::WorkList => METHOD_ASSISTANT_WORK_LIST,
            Self::WorkControl => METHOD_ASSISTANT_WORK_CONTROL,
            Self::Watches => METHOD_ASSISTANT_WATCHES,
            Self::Contact => METHOD_ASSISTANT_CONTACT,
            Self::Policy => METHOD_ASSISTANT_POLICY,
            Self::Devices => METHOD_ASSISTANT_DEVICES,
            Self::Notebook2 => METHOD_ASSISTANT_NOTEBOOK,
            Self::Automation => METHOD_ASSISTANT_AUTOMATION,
            Self::Topics => METHOD_ASSISTANT_TOPICS,
            Self::ResultDecision => METHOD_ASSISTANT_RESULT_DECISION,
            Self::Cooperation => METHOD_ASSISTANT_COOPERATION,
            Self::Defense => METHOD_ASSISTANT_DEFENSE,
            Self::SessionControl => METHOD_ASSISTANT_SESSION_CONTROL,
            Self::Project => METHOD_ASSISTANT_PROJECT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ClientChannel;

    #[test]
    fn exact_owner_methods_never_become_ordinary_session_methods() {
        for kind in AssistantReview::ALL {
            assert_eq!(AssistantReview::from_method(kind.method()), Some(kind));
            assert_eq!(AssistantReview::from_feature(kind.feature()), Some(kind));
            assert!(ClientChannel::Assistant.session_method_allowed(kind.method()));
            assert!(!ClientChannel::Session.session_method_allowed(kind.method()));
            assert!(!ClientChannel::Endpoint.session_method_allowed(kind.method()));
            assert!(!ClientChannel::Dod.session_method_allowed(kind.method()));
            assert_eq!(AssistantReview::from_feature(kind.method()), None);
        }
    }

    #[test]
    fn wire_names_are_fixed() {
        use AssistantReview as Review;
        let names = [
            (
                Review::Learning,
                "assistant.learning.v1",
                "assistant.learning",
            ),
            (Review::Memory, "assistant.memory.v1", "assistant.memory"),
            (
                Review::Planning,
                "assistant.planning.v1",
                "assistant.planning",
            ),
            (
                Review::Outreach,
                "assistant.outreach.v1",
                "assistant.outreach",
            ),
            (
                Review::Scheduling,
                "assistant.scheduling.v1",
                "assistant.scheduling",
            ),
            (
                Review::PersonaEditor,
                "assistant.persona-editor.v1",
                "assistant.persona-editor",
            ),
            (
                Review::LearningControl,
                "assistant.learning-control.v1",
                "assistant.learning-control",
            ),
            (
                Review::ChatSettings,
                "assistant.chat-settings.v1",
                "assistant.chat-settings",
            ),
            (Review::Threads, "assistant.threads.v1", "assistant.threads"),
            (Review::Intents, "assistant.intents.v1", "assistant.intents"),
            (
                Review::Capabilities,
                "assistant.capabilities.v1",
                "assistant.capabilities",
            ),
            (
                Review::Provisioning,
                "assistant.provisioning.v1",
                "assistant.provisioning",
            ),
            (Review::Notices, "assistant.notices.v1", "assistant.notices"),
            (
                Review::Approvals,
                "assistant.approvals.v1",
                "assistant.approvals",
            ),
            (
                Review::WorkList,
                "assistant.work.page.v1",
                "assistant.work.page",
            ),
            (
                Review::WorkControl,
                "assistant.work.control.v1",
                "assistant.work.control",
            ),
            (Review::Watches, "assistant.watches.v1", "assistant.watches"),
            (Review::Contact, "assistant.contact.v1", "assistant.contact"),
            (Review::Policy, "assistant.policy.v1", "assistant.policy"),
            (Review::Devices, "assistant.devices.v1", "assistant.devices"),
            (
                Review::Notebook2,
                "assistant.notebook.v1",
                "assistant.notebook",
            ),
            (
                Review::Automation,
                "assistant.automation.v1",
                "assistant.automation",
            ),
            (Review::Topics, "assistant.topics.v1", "assistant.topics"),
            (
                Review::ResultDecision,
                "assistant.result-decision.v1",
                "assistant.result-decision",
            ),
            (
                Review::Cooperation,
                "assistant.cooperation.v1",
                "assistant.cooperation",
            ),
            (
                Review::Defense,
                "assistant.defense-assignment.v1",
                "assistant.defense-assignment",
            ),
            (
                Review::SessionControl,
                "assistant.session-control.v1",
                "assistant.session-control",
            ),
            (
                Review::Project,
                "assistant.project.v1",
                "assistant.project.bind",
            ),
        ];
        assert_eq!(names.map(|(kind, _, _)| kind), Review::ALL);
        for (kind, feature, method) in names {
            assert_eq!(kind.feature(), feature);
            assert_eq!(kind.method(), method);
        }
    }

    #[test]
    fn conversation_methods_are_not_review_kinds() {
        for (feature, method) in [
            ("assistant.submit.v2", "assistant.turn.submit.v2"),
            ("assistant.history.v2", "assistant.history.get.v2"),
            ("assistant.turn-live.v1", "assistant.turn.live"),
            ("assistant.attachment.put.v1", "assistant.attachment.put"),
            ("assistant.attachment.read.v1", "assistant.attachment.read"),
            (
                "assistant.attachment.capability.v1",
                "assistant.attachment.capability",
            ),
        ] {
            assert_eq!(AssistantReview::from_feature(feature), None);
            assert_eq!(AssistantReview::from_method(method), None);
        }
    }
}
