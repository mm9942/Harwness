//! Standing contact mode, muted topics and the reason of one message that the
//! assistant started. The mode never adds a tool, a topic or network access.
//! No candidate text, recipient or address can enter this channel.

use std::{collections::HashSet, num::NonZeroU64};

use harw_types::ItemId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError, is_personal_interaction_item_id,
    notices::{cursor, label, page, reviewable, token, web_url, zone},
};

pub const ASSISTANT_CONTACT_TOPICS: usize = 32;
/// Topics on one page that this device may allow or withdraw.
pub const ASSISTANT_CONTACT_OFFERS: usize = 16;
pub const ASSISTANT_CONTACT_MIN_HOURS: u16 = 24;
pub const ASSISTANT_CONTACT_MAX_HOURS: u16 = 720;
const DAY: u16 = 24 * 60;

fn interval(hours: u16) -> bool {
    (ASSISTANT_CONTACT_MIN_HOURS..=ASSISTANT_CONTACT_MAX_HOURS).contains(&hours)
}

/// Requested reminders are not affected by this mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantContactMode {
    Off,
    FollowUps,
    Personal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantContactKind {
    TopicQuestion,
    FollowUp,
    Connection,
    ResearchFinding,
    Suggestion,
    ReflectionSummary,
}

/// The rule that allowed one message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantContactRule {
    SingleApproval,
    FollowUps,
    Personal,
    ResearchInitiative,
}

/// A topic under a handle that is valid for this device only.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactTopic {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub muted: bool,
    /// The approval of the muted topic is still valid.
    pub can_unmute: bool,
}

impl AssistantContactTopic {
    fn valid(&self) -> bool {
        token(&self.id)
            && self.label.as_deref().is_none_or(label)
            && (!self.can_unmute || self.muted)
    }
}

/// Local minutes after midnight in the named IANA time zone.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactQuiet {
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
}

impl AssistantContactQuiet {
    fn valid(&self) -> bool {
        zone(&self.time_zone)
            && self.from_minute < DAY
            && self.until_minute < DAY
            && self.from_minute != self.until_minute
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactSource {
    /// Withdrawn, deleted or no longer authorized for this device.
    Unavailable,
    Memory {
        label: String,
        revision: u64,
    },
    Conversation {
        recorded_at: Timestamp,
    },
    Web {
        name: String,
        url: String,
        observed_at: Timestamp,
    },
}

impl AssistantContactSource {
    fn valid(&self, checked_at: Timestamp) -> bool {
        match self {
            Self::Unavailable => true,
            Self::Memory { label: name, .. } => label(name),
            Self::Conversation { recorded_at } => *recorded_at <= checked_at,
            Self::Web {
                name,
                url,
                observed_at,
            } => label(name) && web_url(url) && *observed_at <= checked_at,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactTarget {
    /// A message that the assistant started.
    Message {
        item: ItemId,
    },
    Topic {
        id: String,
    },
}

impl AssistantContactTarget {
    fn valid(&self) -> bool {
        match self {
            Self::Message { item } => is_personal_interaction_item_id(item),
            Self::Topic { id } => token(id),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactChange {
    SetMode {
        mode: AssistantContactMode,
    },
    SetResearch {
        enabled: bool,
    },
    SetInterval {
        hours: u16,
    },
    /// The host doubles the minimum interval, up to 720 hours.
    LessOften,
    Mute {
        target: AssistantContactTarget,
    },
    Unmute {
        topic: String,
    },
}

impl AssistantContactChange {
    /// Whether this change can be a reduction at all. Necessary but not
    /// sufficient: the host compares it with the stored policy.
    #[must_use]
    pub fn may_reduce(&self) -> bool {
        !matches!(
            self,
            Self::SetMode {
                mode: AssistantContactMode::Personal
            } | Self::SetResearch { enabled: true }
                | Self::Unmute { .. }
        )
    }

    fn valid(&self) -> bool {
        match self {
            Self::SetMode { .. } | Self::SetResearch { .. } | Self::LessOften => true,
            Self::SetInterval { hours } => interval(*hours),
            Self::Mute { target } => target.valid(),
            Self::Unmute { topic } => token(topic),
        }
    }
}

/// A topic that this device may allow for contact or withdraw again.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactOffer {
    /// The same handle as in [`AssistantContactTopic`].
    pub id: String,
    /// None once the source no longer stands for this device. Names can be
    /// sensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub allowed: bool,
    pub muted: bool,
    pub can_allow: bool,
    pub can_withdraw: bool,
}

impl AssistantContactOffer {
    fn valid(&self) -> bool {
        token(&self.id)
            && self.label.as_deref().is_none_or(label)
            && !(self.can_allow && (self.allowed || self.muted || self.label.is_none()))
            && (!self.can_withdraw || self.allowed)
    }
}

/// When the daily look back runs, in the named IANA time zone.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactLookBackSetting {
    /// Local minutes after midnight.
    pub from_minute: u16,
    pub time_zone: String,
    pub with_topics: bool,
}

impl AssistantContactLookBackSetting {
    fn valid(&self) -> bool {
        self.from_minute < DAY && zone(&self.time_zone)
    }
}

/// The daily look back at the main conversation. The named model gets it.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactLookBack {
    /// Not readable now. This is not "off".
    Unknown,
    Off {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        can_enable: bool,
    },
    On {
        setting: AssistantContactLookBackSetting,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Switched on by another device of the owner. Only that device or the
    /// server changes it.
    OtherDevice,
}

impl AssistantContactLookBack {
    fn valid(&self) -> bool {
        let named = |provider: &Option<String>, model: &Option<String>| {
            [provider, model]
                .into_iter()
                .all(|name| name.as_deref().is_none_or(label))
        };
        match self {
            Self::Unknown | Self::OtherDevice => true,
            Self::Off {
                provider,
                model,
                can_enable,
            } => named(provider, model) && (!can_enable || (provider.is_some() && model.is_some())),
            Self::On {
                setting,
                provider,
                model,
            } => setting.valid() && named(provider, model),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactTopics {
    pub offers: Vec<AssistantContactOffer>,
    pub look_back: AssistantContactLookBack,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

impl AssistantContactTopics {
    fn valid(&self, after: Option<&str>) -> bool {
        let mut ids = HashSet::new();
        self.look_back.valid()
            && page(
                self.offers.len(),
                ASSISTANT_CONTACT_OFFERS,
                after,
                self.next.as_deref(),
            )
            && self
                .offers
                .iter()
                .all(|offer| offer.valid() && ids.insert(offer.id.as_str()))
    }
}

/// Every one of these needs `PreviewTopics` and `ApplyTopics`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactTopicsChange {
    Allow {
        topic: String,
    },
    Withdraw {
        topic: String,
    },
    /// None switches the look back off.
    SetLookBack {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setting: Option<AssistantContactLookBackSetting>,
    },
}

impl AssistantContactTopicsChange {
    fn valid(&self) -> bool {
        match self {
            Self::Allow { topic } | Self::Withdraw { topic } => token(topic),
            Self::SetLookBack { setting } => setting
                .as_ref()
                .is_none_or(AssistantContactLookBackSetting::valid),
        }
    }
}

/// Raising contact is only possible through `Preview` and `Apply`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactAction {
    Inspect {
        /// Continues the topics of an earlier view.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    Why {
        message: ItemId,
    },
    /// Takes effect at once, because it can only reduce contact.
    Reduce {
        expected: u64,
        change: AssistantContactChange,
    },
    Preview {
        expected: u64,
        change: AssistantContactChange,
    },
    Apply {
        expected: u64,
        change: AssistantContactChange,
        review: String,
        review_until: Timestamp,
    },
    /// The topics of this device and the daily look back. An older host
    /// refuses it.
    Topics {
        /// Continues the offers of an earlier page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// An older host refuses it.
    PreviewTopics {
        expected: u64,
        change: AssistantContactTopicsChange,
    },
    /// An older host refuses it.
    ApplyTopics {
        expected: u64,
        change: AssistantContactTopicsChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantContactAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(
            self,
            Self::Reduce { .. } | Self::Apply { .. } | Self::ApplyTopics { .. }
        )
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtain the local owner's sharing revision on the first view, then bind
    /// it to every further action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantContactAction,
}

impl AssistantContactRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantContactAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let shared = self.sharing_revision.is_some();
        let valid = match &self.action {
            Inspect { after } => after.as_deref().is_none_or(|after| shared && cursor(after)),
            Topics { after } => shared && after.as_deref().is_none_or(cursor),
            Why { message } => shared && is_personal_interaction_item_id(message),
            Reduce { expected, change } => {
                shared && *expected < u64::MAX && change.valid() && change.may_reduce()
            }
            Preview { expected, change } => shared && *expected < u64::MAX && change.valid(),
            Apply {
                expected,
                change,
                review,
                ..
            } => shared && *expected < u64::MAX && change.valid() && token(review),
            PreviewTopics { expected, change } => shared && *expected < u64::MAX && change.valid(),
            ApplyTopics {
                expected,
                change,
                review,
                ..
            } => shared && *expected < u64::MAX && change.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactView {
    pub mode: AssistantContactMode,
    /// The separate switch for sharing research without a request.
    pub research_initiative: bool,
    pub interval_hours: u16,
    /// None means no limit was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_limit: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_limit: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet: Option<AssistantContactQuiet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_until: Option<Timestamp>,
    pub topics: Vec<AssistantContactTopic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

impl AssistantContactView {
    fn valid(&self, after: Option<&str>) -> bool {
        let mut ids = HashSet::new();
        interval(self.interval_hours)
            && self.quiet.as_ref().is_none_or(AssistantContactQuiet::valid)
            && page(
                self.topics.len(),
                ASSISTANT_CONTACT_TOPICS,
                after,
                self.next.as_deref(),
            )
            && self
                .topics
                .iter()
                .all(|topic| topic.valid() && ids.insert(topic.id.as_str()))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactReason {
    pub message: ItemId,
    pub contact: AssistantContactKind,
    /// None means the topic is unknown or no longer available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<AssistantContactTopic>,
    pub source: AssistantContactSource,
    pub rule: AssistantContactRule,
    /// The policy that allowed the message, at most the current one.
    pub policy_revision: u64,
    pub sent_at: Timestamp,
}

impl AssistantContactReason {
    fn valid(&self, policy_revision: u64, checked_at: Timestamp) -> bool {
        self.topic.as_ref().is_none_or(AssistantContactTopic::valid)
            && self.source.valid(checked_at)
            && (self.source != AssistantContactSource::Unavailable || self.topic.is_none())
            && self.policy_revision <= policy_revision
            && self.sent_at <= checked_at
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContactResult {
    View {
        view: Box<AssistantContactView>,
    },
    Reason {
        reason: Box<AssistantContactReason>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// The change allows more contact than the stored policy.
        raises: bool,
    },
    Applied {
        revision: u64,
        /// Queued messages dropped by the change. None means not counted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        withdrawn: Option<u16>,
    },
    /// The stored policy already says so.
    Unchanged,
    Conflict,
    Protected,
    /// Answers only the action of the same name.
    Topics {
        topics: Box<AssistantContactTopics>,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContactReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub policy_revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantContactResult,
}

impl AssistantContactReply {
    pub fn validate_for(&self, request: &AssistantContactRequest) -> Result<(), UiaProtocolError> {
        use AssistantContactAction as A;
        use AssistantContactResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let current = |until| reviewable(until, self.checked_at, self.expires_at);
        let applied = |revision: u64, expected: u64| {
            self.writable && self.policy_revision == revision && revision == expected + 1
        };
        let valid = match (&request.action, &self.result) {
            (A::Inspect { after }, R::View { view }) => view.valid(after.as_deref()),
            (A::Why { message }, R::Reason { reason }) => {
                reason.message == *message && reason.valid(self.policy_revision, self.checked_at)
            }
            (A::Topics { after }, R::Topics { topics }) => topics.valid(after.as_deref()),
            (
                A::Preview { expected, .. } | A::PreviewTopics { expected, .. },
                R::Review {
                    review,
                    review_until,
                    ..
                },
            ) => {
                self.writable
                    && self.policy_revision == *expected
                    && token(review)
                    && current(*review_until)
            }
            (A::Reduce { expected, .. }, R::Applied { revision, .. }) => {
                applied(*revision, *expected)
            }
            (
                A::Apply {
                    expected,
                    review_until,
                    ..
                }
                | A::ApplyTopics {
                    expected,
                    review_until,
                    ..
                },
                R::Applied { revision, .. },
            ) => applied(*revision, *expected) && current(*review_until),
            (
                A::Reduce { expected, .. }
                | A::Preview { expected, .. }
                | A::Apply { expected, .. }
                | A::PreviewTopics { expected, .. }
                | A::ApplyTopics { expected, .. },
                R::Conflict,
            ) => *expected != self.policy_revision,
            (A::Reduce { .. } | A::Apply { .. } | A::ApplyTopics { .. }, R::Unchanged)
            | (
                A::Why { .. }
                | A::Reduce { .. }
                | A::Preview { .. }
                | A::Apply { .. }
                | A::Topics { .. }
                | A::PreviewTopics { .. }
                | A::ApplyTopics { .. },
                R::Protected,
            ) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{
        TestResult, at, bindings, fits, request, round, strict, wide,
    };
    use harw_types::ContentDigest;
    use serde_json::Value;

    fn select(action: AssistantContactAction) -> TestResult<AssistantContactRequest> {
        Ok(serde_json::from_value(request(Some(7), &action))?)
    }

    fn opening() -> TestResult<ItemId> {
        Ok(crate::uia::personal_interaction_item_id(
            ContentDigest::of(b"opening"),
        )?)
    }

    fn reply(
        request: &AssistantContactRequest,
        policy_revision: u64,
        result: AssistantContactResult,
    ) -> TestResult<AssistantContactReply> {
        Ok(AssistantContactReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            policy_revision,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            writable: true,
            result,
        })
    }

    fn view() -> AssistantContactView {
        AssistantContactView {
            mode: AssistantContactMode::FollowUps,
            research_initiative: false,
            interval_hours: 24,
            daily_limit: Some(1),
            weekly_limit: None,
            quiet: Some(AssistantContactQuiet {
                time_zone: "Europe/Berlin".into(),
                from_minute: 1320,
                until_minute: 420,
            }),
            paused_until: None,
            topics: vec![AssistantContactTopic {
                id: "ab".repeat(32),
                label: Some("Garden".into()),
                muted: true,
                can_unmute: true,
            }],
            next: None,
        }
    }

    #[test]
    fn a_view_is_bound_and_bounded() -> TestResult {
        let request = select(AssistantContactAction::Inspect { after: None })?;
        let shown = |view| {
            reply(
                &request,
                4,
                AssistantContactResult::View {
                    view: Box::new(view),
                },
            )
        };
        let answer = shown(view())?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action"])?;
        strict(
            &answer,
            &[
                "",
                "/result",
                "/result/view",
                "/result/view/quiet",
                "/result/view/topics/0",
            ],
        )?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantContactReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;
        for hours in [23, 721] {
            let mut wrong = view();
            wrong.interval_hours = hours;
            assert!(shown(wrong)?.validate_for(&request).is_err());
        }
        let mut wrong = view();
        wrong.topics[0].muted = false;
        assert!(shown(wrong)?.validate_for(&request).is_err());
        let mut wrong = view();
        wrong.topics.push(wrong.topics[0].clone());
        assert!(shown(wrong)?.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn more_contact_needs_a_preview() -> TestResult {
        use AssistantContactChange::*;
        for (change, reduces, valid) in [
            (
                SetMode {
                    mode: AssistantContactMode::Off,
                },
                true,
                true,
            ),
            (
                SetMode {
                    mode: AssistantContactMode::Personal,
                },
                false,
                true,
            ),
            (SetResearch { enabled: false }, true, true),
            (SetResearch { enabled: true }, false, true),
            (SetInterval { hours: 720 }, true, true),
            (SetInterval { hours: 23 }, false, false),
            (SetInterval { hours: 721 }, false, false),
            (LessOften, true, true),
            (
                Mute {
                    target: AssistantContactTarget::Message { item: opening()? },
                },
                true,
                true,
            ),
            (
                Mute {
                    target: AssistantContactTarget::Message {
                        item: "personal-1".try_into()?,
                    },
                },
                false,
                false,
            ),
            (
                Unmute {
                    topic: "ab".repeat(32),
                },
                false,
                true,
            ),
        ] {
            let reduce = select(AssistantContactAction::Reduce {
                expected: 4,
                change: change.clone(),
            })?;
            assert_eq!(reduce.validate().is_ok(), reduces);
            assert!(reduce.action.writes());
            let preview = select(AssistantContactAction::Preview {
                expected: 4,
                change,
            })?;
            assert_eq!(preview.validate().is_ok(), valid);
        }
        let mute = select(AssistantContactAction::Reduce {
            expected: 4,
            change: Mute {
                target: AssistantContactTarget::Topic {
                    id: "ab".repeat(32),
                },
            },
        })?;
        strict(
            &mute,
            &["/action", "/action/change", "/action/change/target"],
        )?;
        let mut unbound = mute.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());

        let applied = |revision| AssistantContactResult::Applied {
            revision,
            withdrawn: Some(0),
        };
        reply(&mute, 5, applied(5))?.validate_for(&mute)?;
        assert!(reply(&mute, 6, applied(6))?.validate_for(&mute).is_err());
        assert!(reply(&mute, 6, applied(5))?.validate_for(&mute).is_err());
        reply(&mute, 6, AssistantContactResult::Conflict)?.validate_for(&mute)?;
        let same = reply(&mute, 4, AssistantContactResult::Conflict)?;
        assert!(same.validate_for(&mute).is_err());
        reply(&mute, 4, AssistantContactResult::Unchanged)?.validate_for(&mute)?;

        let change = SetMode {
            mode: AssistantContactMode::Personal,
        };
        let preview = select(AssistantContactAction::Preview {
            expected: 4,
            change: change.clone(),
        })?;
        for (until, valid) in [(190, true), (191, false)] {
            let result = AssistantContactResult::Review {
                review: "cd".repeat(32),
                review_until: at(until)?,
                raises: true,
            };
            let answer = reply(&preview, 4, result)?;
            assert_eq!(answer.validate_for(&preview).is_ok(), valid);
            assert!(answer.validate_for(&mute).is_err());
            let apply = select(AssistantContactAction::Apply {
                expected: 4,
                change: change.clone(),
                review: "cd".repeat(32),
                review_until: at(until)?,
            })?;
            let answer = reply(&apply, 5, applied(5))?;
            assert_eq!(answer.validate_for(&apply).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn an_unavailable_source_names_no_topic() -> TestResult {
        let request = select(AssistantContactAction::Why {
            message: opening()?,
        })?;
        let why = |topic, source, revision| -> TestResult<AssistantContactReply> {
            reply(
                &request,
                4,
                AssistantContactResult::Reason {
                    reason: Box::new(AssistantContactReason {
                        message: opening()?,
                        contact: AssistantContactKind::FollowUp,
                        topic,
                        source,
                        rule: AssistantContactRule::FollowUps,
                        policy_revision: revision,
                        sent_at: at(50)?,
                    }),
                },
            )
        };
        let topic = view().topics.pop();
        let memory = || AssistantContactSource::Memory {
            label: "Garden plan".into(),
            revision: 2,
        };
        let answer = why(topic.clone(), memory(), 4)?;
        answer.validate_for(&request)?;
        round(&answer)?;
        strict(&answer, &["/result/reason", "/result/reason/source"])?;
        assert!(why(None, memory(), 5)?.validate_for(&request).is_err());
        let gone = AssistantContactSource::Unavailable;
        why(None, gone.clone(), 4)?.validate_for(&request)?;
        assert!(why(topic, gone, 4)?.validate_for(&request).is_err());
        let foreign = select(AssistantContactAction::Why {
            message: crate::uia::personal_interaction_item_id(ContentDigest::of(b"other"))?,
        })?;
        assert!(answer.validate_for(&foreign).is_err());
        Ok(())
    }

    #[test]
    fn a_full_escaped_view_fits_one_message() -> TestResult {
        let request: AssistantContactRequest = serde_json::from_value(wide(request(
            Some(7),
            &AssistantContactAction::Inspect { after: None },
        )))?;
        let mut full = view();
        full.interval_hours = ASSISTANT_CONTACT_MAX_HOURS;
        full.weekly_limit = Some(u8::MAX);
        full.paused_until = Some(at(900)?);
        full.topics = (0..ASSISTANT_CONTACT_TOPICS)
            .map(|index| AssistantContactTopic {
                id: format!("{index:0>64}"),
                label: Some("\"".repeat(256)),
                muted: false,
                can_unmute: false,
            })
            .collect();
        full.next = Some("n".repeat(256));
        let answer = reply(
            &request,
            u64::MAX,
            AssistantContactResult::View {
                view: Box::new(full),
            },
        )?;
        answer.validate_for(&request)?;
        fits(&answer)
    }

    fn setting() -> AssistantContactLookBackSetting {
        AssistantContactLookBackSetting {
            from_minute: 1260,
            time_zone: "Europe/Berlin".into(),
            with_topics: true,
        }
    }

    fn topics() -> AssistantContactTopics {
        AssistantContactTopics {
            offers: vec![AssistantContactOffer {
                id: "ab".repeat(32),
                label: Some("Garden".into()),
                allowed: false,
                muted: false,
                can_allow: true,
                can_withdraw: false,
            }],
            look_back: AssistantContactLookBack::On {
                setting: setting(),
                provider: Some("local".into()),
                model: Some("small".into()),
            },
            next: None,
        }
    }

    #[test]
    fn topics_answer_only_their_own_action() -> TestResult {
        let ask = select(AssistantContactAction::Topics { after: None })?;
        let shown = |topics| {
            reply(
                &ask,
                4,
                AssistantContactResult::Topics {
                    topics: Box::new(topics),
                },
            )
        };
        let answer = shown(topics())?;
        answer.validate_for(&ask)?;
        round(&ask)?;
        round(&answer)?;
        strict(&ask, &["/action"])?;
        strict(
            &answer,
            &[
                "/result",
                "/result/topics",
                "/result/topics/offers/0",
                "/result/topics/look_back",
                "/result/topics/look_back/setting",
            ],
        )?;
        let inspect = select(AssistantContactAction::Inspect { after: None })?;
        assert!(answer.validate_for(&inspect).is_err());
        let old = AssistantContactResult::View {
            view: Box::new(view()),
        };
        assert!(reply(&ask, 4, old)?.validate_for(&ask).is_err());
        let mut unbound = ask.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());

        let refused = |change: fn(&mut AssistantContactOffer)| -> TestResult {
            let mut wrong = topics();
            change(&mut wrong.offers[0]);
            assert!(shown(wrong)?.validate_for(&ask).is_err());
            Ok(())
        };
        refused(|offer| offer.allowed = true)?;
        refused(|offer| offer.muted = true)?;
        refused(|offer| offer.label = None)?;
        refused(|offer| offer.can_withdraw = true)?;
        refused(|offer| offer.id = "short".into())?;
        let mut wrong = topics();
        wrong.offers.push(wrong.offers[0].clone());
        assert!(shown(wrong)?.validate_for(&ask).is_err());

        for (look_back, valid) in [
            (AssistantContactLookBack::Unknown, true),
            (AssistantContactLookBack::OtherDevice, true),
            (
                AssistantContactLookBack::Off {
                    provider: None,
                    model: None,
                    can_enable: false,
                },
                true,
            ),
            (
                AssistantContactLookBack::Off {
                    provider: Some("local".into()),
                    model: None,
                    can_enable: true,
                },
                false,
            ),
            (
                AssistantContactLookBack::On {
                    setting: AssistantContactLookBackSetting {
                        from_minute: 1440,
                        ..setting()
                    },
                    provider: None,
                    model: None,
                },
                false,
            ),
        ] {
            let mut changed = topics();
            changed.look_back = look_back;
            let answer = shown(changed)?;
            round(&answer)?;
            assert_eq!(answer.validate_for(&ask).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn every_change_of_the_topics_needs_its_own_review() -> TestResult {
        use AssistantContactTopicsChange::*;
        for (change, valid) in [
            (
                Allow {
                    topic: "ab".repeat(32),
                },
                true,
            ),
            (
                Withdraw {
                    topic: "ab".repeat(32),
                },
                true,
            ),
            (
                Allow {
                    topic: "Garden".into(),
                },
                false,
            ),
            (SetLookBack { setting: None }, true),
            (
                SetLookBack {
                    setting: Some(setting()),
                },
                true,
            ),
            (
                SetLookBack {
                    setting: Some(AssistantContactLookBackSetting {
                        time_zone: String::new(),
                        ..setting()
                    }),
                },
                false,
            ),
        ] {
            let preview = select(AssistantContactAction::PreviewTopics {
                expected: 4,
                change: change.clone(),
            })?;
            assert_eq!(preview.validate().is_ok(), valid);
            assert!(!preview.action.writes());
            if !valid {
                continue;
            }
            round(&preview)?;
            strict(&preview, &["/action", "/action/change"])?;
            let review = AssistantContactResult::Review {
                review: "cd".repeat(32),
                review_until: at(190)?,
                raises: true,
            };
            reply(&preview, 4, review.clone())?.validate_for(&preview)?;
            assert!(
                reply(&preview, 5, review.clone())?
                    .validate_for(&preview)
                    .is_err()
            );
            let apply = select(AssistantContactAction::ApplyTopics {
                expected: 4,
                change,
                review: "cd".repeat(32),
                review_until: at(190)?,
            })?;
            round(&apply)?;
            strict(&apply, &["/action", "/action/change"])?;
            assert!(apply.action.writes());
            let applied = |revision| AssistantContactResult::Applied {
                revision,
                withdrawn: None,
            };
            reply(&apply, 5, applied(5))?.validate_for(&apply)?;
            assert!(reply(&apply, 6, applied(6))?.validate_for(&apply).is_err());
            assert!(reply(&apply, 4, review)?.validate_for(&apply).is_err());
            reply(&apply, 4, AssistantContactResult::Unchanged)?.validate_for(&apply)?;
            reply(&apply, 6, AssistantContactResult::Conflict)?.validate_for(&apply)?;
            for request in [&preview, &apply] {
                reply(request, 4, AssistantContactResult::Protected)?.validate_for(request)?;
                let same = reply(request, 4, AssistantContactResult::Conflict)?;
                assert!(same.validate_for(request).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn full_escaped_topics_fit_one_message() -> TestResult {
        let request: AssistantContactRequest = serde_json::from_value(wide(request(
            Some(7),
            &AssistantContactAction::Topics { after: None },
        )))?;
        let name = || Some("\"".repeat(192));
        let full = AssistantContactTopics {
            offers: (0..ASSISTANT_CONTACT_OFFERS)
                .map(|index| AssistantContactOffer {
                    id: format!("{index:0>64}"),
                    label: name(),
                    allowed: true,
                    muted: false,
                    can_allow: false,
                    can_withdraw: true,
                })
                .collect(),
            look_back: AssistantContactLookBack::On {
                setting: setting(),
                provider: name(),
                model: name(),
            },
            next: Some("n".repeat(256)),
        };
        let answer = reply(
            &request,
            u64::MAX,
            AssistantContactResult::Topics {
                topics: Box::new(full),
            },
        )?;
        answer.validate_for(&request)?;
        fits(&answer)
    }

    /// Exactly what an installed client sends and stores.
    #[test]
    fn older_messages_keep_their_form() -> TestResult {
        let action = serde_json::json!({"kind": "inspect"});
        let asked: AssistantContactRequest = serde_json::from_value(request(Some(7), &action))?;
        assert_eq!(serde_json::to_value(&asked.action)?, action);
        let shown = serde_json::json!({
            "mode": "personal", "research_initiative": true, "interval_hours": 48,
            "topics": [{"id": "ab".repeat(32), "muted": false, "can_unmute": false}],
        });
        let view: AssistantContactView = serde_json::from_value(shown.clone())?;
        assert_eq!(serde_json::to_value(&view)?, shown);
        Ok(())
    }
}
