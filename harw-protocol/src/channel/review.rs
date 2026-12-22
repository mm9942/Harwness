//! Exclusive feature and method pairs on the personal Assistant carrier.

use super::{
    ASSISTANT_LEARNING_FEATURE, ASSISTANT_MEMORY_FEATURE, ASSISTANT_OUTREACH_FEATURE,
    ASSISTANT_PLANNING_FEATURE, ASSISTANT_SCHEDULING_FEATURE,
};
use crate::methods::{
    METHOD_ASSISTANT_LEARNING, METHOD_ASSISTANT_MEMORY, METHOD_ASSISTANT_OUTREACH,
    METHOD_ASSISTANT_PLANNING, METHOD_ASSISTANT_SCHEDULING,
};

/// A separately authorized operation. No carrier may mix domains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantReview {
    Learning,
    Memory,
    Planning,
    Outreach,
    Scheduling,
}

impl AssistantReview {
    pub const ALL: [Self; 5] = [
        Self::Learning,
        Self::Memory,
        Self::Planning,
        Self::Outreach,
        Self::Scheduling,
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
}
