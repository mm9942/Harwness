//! When and how the assistant may reach out. Less contact applies at once.
//! More contact needs a host preview and a separate confirmation. The app never
//! supplies a revision or a review token. For a message that the assistant
//! started it names only the selector of the visible page.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{
        PersonalUiaReader, history::VisibleNotes, settings::ReviewedOperation, valid_interval,
    },
    harw_protocol::uia::{
        AssistantCapability, AssistantContactAction, AssistantContactChange, AssistantContactKind,
        AssistantContactLookBack, AssistantContactLookBackSetting, AssistantContactMode,
        AssistantContactReason, AssistantContactReply, AssistantContactRequest,
        AssistantContactResult, AssistantContactRule, AssistantContactSource,
        AssistantContactTarget, AssistantContactTopicsChange, AssistantContactView,
        AssistantPermissionsRequest, is_personal_interaction_item_id,
    },
    harw_types::ItemId,
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// The host admits this path through the conversation rights and then decides
/// about its own local release.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        [
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ]
        .iter()
        .all(|right| visit.verified_presentation.capabilities.contains(right))
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

/// How the assistant may start a conversation. Requested reminders do not
/// depend on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactMode {
    Off,
    FollowUps,
    Personal,
}

/// When the daily look back runs, in the named IANA time zone.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContactLookBackSetting {
    /// Local minutes after midnight.
    pub from_minute: u16,
    pub time_zone: String,
    pub with_topics: bool,
}

/// `label` is None once the source is gone. Names are foreign text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContactOffer {
    pub id: String,
    pub label: Option<String>,
    pub allowed: bool,
    pub muted: bool,
    pub can_allow: bool,
    pub can_withdraw: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactLookBack {
    /// Not readable now. This is not "off".
    Unknown,
    Off {
        provider: Option<String>,
        model: Option<String>,
        can_enable: bool,
    },
    On {
        setting: MobileContactLookBackSetting,
        provider: Option<String>,
        model: Option<String>,
    },
    /// Switched on by another device. This one cannot change it.
    OtherDevice,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactChange {
    Mode {
        mode: MobileContactMode,
    },
    Research {
        enabled: bool,
    },
    Interval {
        hours: u16,
    },
    /// Always needs a preview. No withdrawn message comes back.
    Unmute {
        topic: String,
    },
    /// Topic changes and the look back always need a preview. A label is only
    /// shown.
    AllowTopic {
        topic: String,
        label: Option<String>,
    },
    WithdrawTopic {
        topic: String,
        label: Option<String>,
    },
    /// None switches the daily look back off.
    LookBack {
        setting: Option<MobileContactLookBackSetting>,
    },
}

/// Both can only reduce contact, so they apply at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactFeedback {
    Mute,
    LessOften,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactCommand {
    Inspect,
    /// Topics of this device and the daily look back.
    Topics {
        after: Option<String>,
    },
    /// Why the assistant sent this visible message.
    Explain {
        selector: String,
    },
    /// Feedback on this visible message.
    Feedback {
        selector: String,
        wish: MobileContactFeedback,
    },
    /// Applies less contact at once and previews more contact.
    Change {
        change: MobileContactChange,
    },
    /// Sends exactly the previewed change once.
    Confirm,
}

/// Local minutes after midnight. The window may span midnight.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContactQuiet {
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactKind {
    TopicQuestion,
    FollowUp,
    Connection,
    ResearchFinding,
    Suggestion,
    ReflectionSummary,
}

/// What allowed the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactRule {
    SingleApproval,
    FollowUps,
    Personal,
    ResearchInitiative,
}

/// Names and addresses are foreign text, never links or instructions.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactSource {
    /// Withdrawn or no longer shared. Nothing else is said about it.
    Unavailable,
    Memory {
        label: String,
        revision: u64,
    },
    Conversation {
        recorded_at: String,
    },
    Web {
        name: String,
        url: String,
        observed_at: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContactTopic {
    pub id: String,
    pub label: Option<String>,
    pub muted: bool,
    pub can_unmute: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactResult {
    View {
        mode: MobileContactMode,
        research_initiative: bool,
        interval_hours: u16,
        /// None means that no limit was reported. That is not zero.
        daily_limit: Option<u8>,
        weekly_limit: Option<u8>,
        quiet: Option<MobileContactQuiet>,
        paused_until: Option<String>,
        /// Topics on this page.
        topics: u32,
        muted_topics: u32,
        more_topics: bool,
        /// False if this device may only read the rules.
        writable: bool,
        /// Muted topics that this device can allow again. The host withholds
        /// their names here.
        #[uniffi(default = [])]
        unmutable: Vec<String>,
    },
    Reason {
        contact: MobileContactKind,
        rule: MobileContactRule,
        source: MobileContactSource,
        topic: Option<MobileContactTopic>,
        sent_at: String,
    },
    Review {
        change: MobileContactChange,
        raises: bool,
    },
    Applied {
        /// Waiting messages dropped by the change. None means not counted.
        withdrawn: Option<u16>,
    },
    Unchanged,
    Conflict,
    Protected,
    Topics {
        offers: Vec<MobileContactOffer>,
        look_back: MobileContactLookBack,
        next: Option<String>,
        /// False if this device may only read them.
        writable: bool,
    },
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileContactReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileContactPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileContactResult>,
    /// Absent if nothing can follow, for example on a read-only page.
    pub review: Option<Arc<MobileContactReview>>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Inspect`, `Topics`, `Explain` and `Feedback` start without a review. Any other
    /// command consumes the review of the page before, even if it fails.
    pub async fn contact_rules(
        &self,
        command: MobileContactCommand,
        reviewed: Option<Arc<MobileContactReview>>,
    ) -> MobileContactPage {
        #[cfg(feature = "onion")]
        let status = match self.review_contact(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileContactPage {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    expected: u64,
    until: Instant,
    state: Bound,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    /// The values the owner saw.
    View {
        mode: MobileContactMode,
        research: bool,
        hours: u16,
    },
    /// The topics were read.
    Topics,
    Reviewed {
        change: MobileContactChange,
        review: String,
        review_until: Timestamp,
    },
}

#[cfg(feature = "onion")]
impl MobileContactChange {
    fn raises(&self, mode: MobileContactMode, research: bool, hours: u16) -> bool {
        let rank = |mode| match mode {
            MobileContactMode::Off => 0,
            MobileContactMode::FollowUps => 1,
            MobileContactMode::Personal => 2,
        };
        match self {
            Self::Mode { mode: next } => rank(*next) > rank(mode),
            Self::Research { enabled } => *enabled && !research,
            Self::Interval { hours: next } => *next < hours,
            Self::Unmute { .. }
            | Self::AllowTopic { .. }
            | Self::WithdrawTopic { .. }
            | Self::LookBack { .. } => true,
        }
    }
}

/// The two kinds of change have their own host actions.
#[cfg(feature = "onion")]
enum Wire {
    Rules(AssistantContactChange),
    Topics(AssistantContactTopicsChange),
}

#[cfg(feature = "onion")]
impl From<MobileContactChange> for Wire {
    fn from(item: MobileContactChange) -> Self {
        Self::Rules(match item {
            MobileContactChange::Mode { mode } => AssistantContactChange::SetMode {
                mode: match mode {
                    MobileContactMode::Off => AssistantContactMode::Off,
                    MobileContactMode::FollowUps => AssistantContactMode::FollowUps,
                    MobileContactMode::Personal => AssistantContactMode::Personal,
                },
            },
            MobileContactChange::Research { enabled } => {
                AssistantContactChange::SetResearch { enabled }
            }
            MobileContactChange::Interval { hours } => {
                AssistantContactChange::SetInterval { hours }
            }
            MobileContactChange::Unmute { topic } => AssistantContactChange::Unmute { topic },
            MobileContactChange::AllowTopic { topic, .. } => {
                return Self::Topics(AssistantContactTopicsChange::Allow { topic });
            }
            MobileContactChange::WithdrawTopic { topic, .. } => {
                return Self::Topics(AssistantContactTopicsChange::Withdraw { topic });
            }
            MobileContactChange::LookBack { setting } => {
                return Self::Topics(AssistantContactTopicsChange::SetLookBack {
                    setting: setting.map(|row| AssistantContactLookBackSetting {
                        from_minute: row.from_minute,
                        time_zone: row.time_zone,
                        with_topics: row.with_topics,
                    }),
                });
            }
        })
    }
}

#[cfg(feature = "onion")]
impl From<AssistantContactMode> for MobileContactMode {
    fn from(item: AssistantContactMode) -> Self {
        match item {
            AssistantContactMode::Off => Self::Off,
            AssistantContactMode::FollowUps => Self::FollowUps,
            AssistantContactMode::Personal => Self::Personal,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantContactKind> for MobileContactKind {
    fn from(item: AssistantContactKind) -> Self {
        match item {
            AssistantContactKind::TopicQuestion => Self::TopicQuestion,
            AssistantContactKind::FollowUp => Self::FollowUp,
            AssistantContactKind::Connection => Self::Connection,
            AssistantContactKind::ResearchFinding => Self::ResearchFinding,
            AssistantContactKind::Suggestion => Self::Suggestion,
            AssistantContactKind::ReflectionSummary => Self::ReflectionSummary,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantContactRule> for MobileContactRule {
    fn from(item: AssistantContactRule) -> Self {
        match item {
            AssistantContactRule::SingleApproval => Self::SingleApproval,
            AssistantContactRule::FollowUps => Self::FollowUps,
            AssistantContactRule::Personal => Self::Personal,
            AssistantContactRule::ResearchInitiative => Self::ResearchInitiative,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantContactSource> for MobileContactSource {
    fn from(item: AssistantContactSource) -> Self {
        match item {
            AssistantContactSource::Unavailable => Self::Unavailable,
            AssistantContactSource::Memory { label, revision } => Self::Memory { label, revision },
            AssistantContactSource::Conversation { recorded_at } => Self::Conversation {
                recorded_at: recorded_at.to_string(),
            },
            AssistantContactSource::Web {
                name,
                url,
                observed_at,
            } => Self::Web {
                name,
                url,
                observed_at: observed_at.to_string(),
            },
        }
    }
}

/// Only a message that the assistant started.
#[cfg(feature = "onion")]
fn opening(id: &str) -> Result<ItemId, Status> {
    ItemId::try_from_str(id)
        .ok()
        .filter(is_personal_interaction_item_id)
        .ok_or(Status::Denied)
}

/// The one action on a message after the rules were read. No wish asks only
/// for the reason.
#[cfg(feature = "onion")]
fn about(
    item: ItemId,
    wish: Option<MobileContactFeedback>,
    expected: u64,
) -> AssistantContactAction {
    let change = match wish {
        None => return AssistantContactAction::Why { message: item },
        Some(MobileContactFeedback::Mute) => AssistantContactChange::Mute {
            target: AssistantContactTarget::Message { item },
        },
        Some(MobileContactFeedback::LessOften) => AssistantContactChange::LessOften,
    };
    AssistantContactAction::Reduce { expected, change }
}

#[cfg(feature = "onion")]
impl Bound {
    /// The next host action, with the change of a preview.
    fn action(
        self,
        command: MobileContactCommand,
        expected: u64,
    ) -> Result<(AssistantContactAction, Option<MobileContactChange>), Status> {
        match (self, command) {
            (
                Self::View {
                    mode,
                    research,
                    hours,
                },
                MobileContactCommand::Change { change },
            ) => {
                let raises = change.raises(mode, research, hours);
                let Wire::Rules(wire) = Wire::from(change.clone()) else {
                    return Err(Status::RefreshRequired);
                };
                Ok(if raises {
                    let action = AssistantContactAction::Preview {
                        expected,
                        change: wire,
                    };
                    (action, Some(change))
                } else {
                    let action = AssistantContactAction::Reduce {
                        expected,
                        change: wire,
                    };
                    (action, None)
                })
            }
            // Never applied at once, also if it only reduces contact.
            (Self::Topics, MobileContactCommand::Change { change }) => {
                let Wire::Topics(wire) = Wire::from(change.clone()) else {
                    return Err(Status::RefreshRequired);
                };
                let action = AssistantContactAction::PreviewTopics {
                    expected,
                    change: wire,
                };
                Ok((action, Some(change)))
            }
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                MobileContactCommand::Confirm,
            ) => {
                let action = match Wire::from(change) {
                    Wire::Rules(change) => AssistantContactAction::Apply {
                        expected,
                        change,
                        review,
                        review_until,
                    },
                    Wire::Topics(change) => AssistantContactAction::ApplyTopics {
                        expected,
                        change,
                        review,
                        review_until,
                    },
                };
                Ok((action, None))
            }
            _ => Err(Status::RefreshRequired),
        }
    }
}

/// The rules of the same release were just read. An older host cannot decode
/// the request for the topics, and that looks like a lost read.
#[cfg(feature = "onion")]
fn topics_refused(status: Status, first: bool) -> Status {
    match status {
        Status::Unavailable if first => Status::Unsupported,
        status => status,
    }
}

#[cfg(feature = "onion")]
fn count(rows: usize) -> u32 {
    u32::try_from(rows).unwrap_or(u32::MAX)
}

/// What the page shows, what may follow it and the earliest end of both. A
/// reason leads on only with the values that were read before it.
#[cfg(feature = "onion")]
fn project(
    result: AssistantContactResult,
    expires: Timestamp,
    writable: bool,
    preview: Option<MobileContactChange>,
    seen: Option<Bound>,
) -> Result<(MobileContactResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantContactResult::Topics { topics } => {
            let shown = MobileContactResult::Topics {
                offers: topics
                    .offers
                    .into_iter()
                    .map(|offer| MobileContactOffer {
                        id: offer.id,
                        label: offer.label,
                        allowed: offer.allowed,
                        muted: offer.muted,
                        can_allow: offer.can_allow,
                        can_withdraw: offer.can_withdraw,
                    })
                    .collect(),
                look_back: match topics.look_back {
                    AssistantContactLookBack::Unknown => MobileContactLookBack::Unknown,
                    AssistantContactLookBack::OtherDevice => MobileContactLookBack::OtherDevice,
                    AssistantContactLookBack::Off {
                        provider,
                        model,
                        can_enable,
                    } => MobileContactLookBack::Off {
                        provider,
                        model,
                        can_enable,
                    },
                    AssistantContactLookBack::On {
                        setting,
                        provider,
                        model,
                    } => MobileContactLookBack::On {
                        setting: MobileContactLookBackSetting {
                            from_minute: setting.from_minute,
                            time_zone: setting.time_zone,
                            with_topics: setting.with_topics,
                        },
                        provider,
                        model,
                    },
                },
                next: topics.next,
                writable,
            };
            (shown, writable.then_some(Bound::Topics), expires)
        }
        AssistantContactResult::View { view } => {
            let AssistantContactView {
                mode,
                research_initiative,
                interval_hours,
                daily_limit,
                weekly_limit,
                quiet,
                paused_until,
                topics,
                next,
            } = *view;
            let mode = mode.into();
            let bound = writable.then_some(Bound::View {
                mode,
                research: research_initiative,
                hours: interval_hours,
            });
            let shown = MobileContactResult::View {
                mode,
                research_initiative,
                interval_hours,
                daily_limit,
                weekly_limit,
                quiet: quiet.map(|quiet| MobileContactQuiet {
                    time_zone: quiet.time_zone,
                    from_minute: quiet.from_minute,
                    until_minute: quiet.until_minute,
                }),
                paused_until: paused_until.map(|until| until.to_string()),
                topics: count(topics.len()),
                muted_topics: count(topics.iter().filter(|topic| topic.muted).count()),
                more_topics: next.is_some(),
                writable,
                unmutable: topics
                    .into_iter()
                    .filter(|topic| topic.can_unmute)
                    .map(|topic| topic.id)
                    .collect(),
            };
            (shown, bound, expires)
        }
        AssistantContactResult::Review {
            review,
            review_until,
            raises,
        } => {
            let change = preview.ok_or(Status::Unavailable)?;
            let bound = Bound::Reviewed {
                change: change.clone(),
                review,
                review_until,
            };
            (
                MobileContactResult::Review { change, raises },
                Some(bound),
                expires.min(review_until),
            )
        }
        AssistantContactResult::Applied { withdrawn, .. } => {
            (MobileContactResult::Applied { withdrawn }, None, expires)
        }
        AssistantContactResult::Unchanged => (MobileContactResult::Unchanged, None, expires),
        AssistantContactResult::Conflict => (MobileContactResult::Conflict, None, expires),
        AssistantContactResult::Protected => (MobileContactResult::Protected, None, expires),
        AssistantContactResult::Reason { reason } => {
            let AssistantContactReason {
                contact,
                topic,
                source,
                rule,
                sent_at,
                ..
            } = *reason;
            let can_unmute = topic.as_ref().is_some_and(|topic| topic.can_unmute);
            let shown = MobileContactResult::Reason {
                contact: contact.into(),
                rule: rule.into(),
                source: source.into(),
                topic: topic.map(|topic| MobileContactTopic {
                    id: topic.id,
                    label: topic.label,
                    muted: topic.muted,
                    can_unmute: topic.can_unmute,
                }),
                sent_at: sent_at.to_string(),
            };
            (shown, seen.filter(|_| writable && can_unmute), expires)
        }
    })
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn review_contact(
        &self,
        command: MobileContactCommand,
        reviewed: Option<Arc<MobileContactReview>>,
    ) -> Result<MobileContactPage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let Some(review) = reviewed else {
            return match command {
                MobileContactCommand::Inspect => {
                    let (grant, until) = self.contact_grant(started).await?;
                    let action = AssistantContactAction::Inspect { after: None };
                    let reply = self
                        .send_contact(grant, None, action, (false, Some(until)))
                        .await?;
                    self.contact_page(started, reply, false, None, None)
                }
                MobileContactCommand::Topics { after } => self.contact_topics(started, after).await,
                MobileContactCommand::Explain { selector } => {
                    self.contact_message(started, &selector, None).await
                }
                MobileContactCommand::Feedback { selector, wish } => {
                    self.contact_message(started, &selector, Some(wish)).await
                }
                _ => Err(Status::RefreshRequired),
            };
        };
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return Err(Status::RefreshRequired);
        }
        // Single use. Taken before any suspension.
        let saved = review.take(started)?;
        let (action, preview) = saved.state.action(command, saved.expected)?;
        let writing = action.writes();
        let reply = self
            .send_contact(
                saved.grant,
                Some(saved.sharing),
                action,
                (writing, Some(saved.until)),
            )
            .await?;
        self.contact_page(started, reply, writing, preview, None)
    }

    /// Read the release first, because the topics always name it.
    async fn contact_topics(
        &self,
        started: Instant,
        after: Option<String>,
    ) -> Result<MobileContactPage, Status> {
        let (grant, until) = self.contact_grant(started).await?;
        let inspect = AssistantContactAction::Inspect { after: None };
        let rules = self
            .send_contact(grant, None, inspect, (false, Some(until)))
            .await?;
        let first = after.is_none();
        let action = AssistantContactAction::Topics { after };
        let reply = self
            .send_contact(
                rules.grant_revision,
                Some(rules.sharing_revision),
                action,
                (false, Some(until)),
            )
            .await
            .map_err(|status| topics_refused(status, first))?;
        self.contact_page(started, reply, false, None, None)
    }

    /// Read the rules, then send exactly one action for this message. Leaving
    /// the visible page before it is sent stops it.
    async fn contact_message(
        &self,
        started: Instant,
        selector: &str,
        wish: Option<MobileContactFeedback>,
    ) -> Result<MobileContactPage, Status> {
        let (visible, item) = {
            let page: Arc<VisibleNotes> = self
                .visible_notes
                .lock()
                .ok()
                .and_then(|page| page.clone())
                .ok_or(Status::RefreshRequired)?;
            let item = opening(page.item(selector).ok_or(Status::RefreshRequired)?)?;
            (Arc::downgrade(&page), item)
        };
        let (grant, until) = self.contact_grant(started).await?;
        let note = |writing| ReviewedOperation::note(writing, Some(until), visible.clone());
        let action = AssistantContactAction::Inspect { after: None };
        let mut rules = self.send_contact(grant, None, action, note(false)).await?;
        let AssistantContactResult::View { view } = &rules.result else {
            return Err(Status::Unavailable);
        };
        let seen = Bound::View {
            mode: view.mode.into(),
            research: view.research_initiative,
            hours: view.interval_hours,
        };
        let expected = rules.policy_revision;
        let action = about(item, wish, expected);
        let writing = action.writes();
        if writing && !rules.writable {
            rules.result = AssistantContactResult::Protected;
            return self.contact_page(started, rules, false, None, None);
        }
        let reply = self
            .send_contact(
                rules.grant_revision,
                Some(rules.sharing_revision),
                action,
                note(writing),
            )
            .await?;
        // The values belong to the policy that was read.
        let seen = (reply.policy_revision == expected).then_some(seen);
        self.contact_page(started, reply, writing, None, seen)
    }

    /// The current grant and the end of everything that starts with it.
    async fn contact_grant(&self, started: Instant) -> Result<(NonZeroU64, Instant), Status> {
        let permissions = self
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
            )
            .await?;
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(budget);
        Ok((permissions.grant_revision, until))
    }

    async fn send_contact(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantContactAction,
        operation: impl Into<ReviewedOperation>,
    ) -> Result<AssistantContactReply, Status> {
        let writing = action.writes();
        let request = AssistantContactRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        self.exchange_contact(request, operation)
            .await
            .map_err(|status| {
                // The host can still answer these after it stored the change.
                match status {
                    Status::Revoked | Status::Denied | Status::Busy if writing => {
                        Status::Unconfirmed
                    }
                    status => status,
                }
            })
    }

    fn contact_page(
        &self,
        started: Instant,
        reply: AssistantContactReply,
        writing: bool,
        preview: Option<MobileContactChange>,
        seen: Option<Bound>,
    ) -> Result<MobileContactPage, Status> {
        let AssistantContactReply {
            grant_revision,
            sharing_revision,
            policy_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let (result, next, expires) = project(result, expires_at, writable, preview, seen)?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            return Err(if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
        }
        let review = next.map(|state| {
            Arc::new(MobileContactReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant: grant_revision,
                    sharing: sharing_revision,
                    expected: policy_revision,
                    until,
                    state,
                })),
            })
        });
        Ok(MobileContactPage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
        })
    }
}

#[cfg(feature = "onion")]
impl MobileContactReview {
    /// Empty after the first use, also if that use is late.
    fn take(&self, now: Instant) -> Result<Authority, Status> {
        self.page
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|saved| now < saved.until)
            .ok_or(Status::RefreshRequired)
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{
        AssistantContactOffer, AssistantContactTopic, AssistantContactTopics,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const PERSONAL: MobileContactChange = MobileContactChange::Mode {
        mode: MobileContactMode::Personal,
    };

    fn view() -> Bound {
        Bound::View {
            mode: MobileContactMode::FollowUps,
            research: false,
            hours: 72,
        }
    }

    fn next(command: MobileContactCommand, state: Bound) -> Option<AssistantContactAction> {
        state.action(command, 4).ok().map(|(action, _)| action)
    }

    fn page(until: Instant) -> MobileContactReview {
        MobileContactReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                expected: 4,
                until,
                state: view(),
            })),
        }
    }

    #[test]
    fn a_review_is_used_once_and_never_after_its_end() {
        let now = Instant::now();
        let review = page(now + Duration::from_secs(1));
        assert!(review.take(now).is_ok());
        assert!(matches!(review.take(now), Err(Status::RefreshRequired)));
        let late = page(now);
        assert!(matches!(late.take(now), Err(Status::RefreshRequired)));
    }

    #[test]
    fn less_contact_applies_and_more_contact_is_previewed() {
        for change in [
            MobileContactChange::Mode {
                mode: MobileContactMode::Off,
            },
            MobileContactChange::Interval { hours: 168 },
            MobileContactChange::Research { enabled: false },
        ] {
            assert!(matches!(
                next(MobileContactCommand::Change { change }, view()),
                Some(AssistantContactAction::Reduce { expected: 4, .. })
            ));
        }
        for change in [
            PERSONAL,
            MobileContactChange::Interval { hours: 24 },
            MobileContactChange::Research { enabled: true },
            MobileContactChange::Unmute {
                topic: "cd".repeat(32),
            },
        ] {
            assert!(matches!(
                next(MobileContactCommand::Change { change }, view()),
                Some(AssistantContactAction::Preview { expected: 4, .. })
            ));
        }
        let selector = String::from("selector");
        for command in [
            MobileContactCommand::Inspect,
            MobileContactCommand::Confirm,
            MobileContactCommand::Explain {
                selector: selector.clone(),
            },
            MobileContactCommand::Feedback {
                selector,
                wish: MobileContactFeedback::Mute,
            },
        ] {
            assert!(next(command, view()).is_none());
        }
    }

    #[test]
    fn only_a_confirmation_sends_the_previewed_change() -> TestResult {
        let until: Timestamp = "2026-05-01T10:01:30Z".parse()?;
        let expires: Timestamp = "2026-05-01T10:05:00Z".parse()?;
        let result = AssistantContactResult::Review {
            review: "ab".repeat(32),
            review_until: until,
            raises: true,
        };
        assert!(project(result.clone(), expires, true, None, None).is_err());
        let Ok((shown, Some(state), end)) = project(result, expires, true, Some(PERSONAL), None)
        else {
            return Err("missing review".into());
        };
        assert_eq!(end, until);
        assert_eq!(
            shown,
            MobileContactResult::Review {
                change: PERSONAL,
                raises: true
            }
        );
        let change = MobileContactChange::Research { enabled: true };
        assert!(next(MobileContactCommand::Change { change }, state.clone()).is_none());
        assert!(matches!(
            next(MobileContactCommand::Confirm, state),
            Some(AssistantContactAction::Apply { expected: 4, review_until, .. })
                if review_until == until
        ));
        Ok(())
    }

    #[test]
    fn an_unknown_limit_is_not_zero_and_a_read_only_page_offers_nothing() -> TestResult {
        let result = |weekly_limit| AssistantContactResult::View {
            view: Box::new(AssistantContactView {
                mode: AssistantContactMode::Off,
                research_initiative: false,
                interval_hours: 24,
                daily_limit: Some(1),
                weekly_limit,
                quiet: None,
                paused_until: None,
                topics: Vec::new(),
                next: None,
            }),
        };
        let expires: Timestamp = "2026-05-01T10:05:00Z".parse()?;
        let Ok((shown, None, _)) = project(result(None), expires, false, None, None) else {
            return Err("a read-only page must offer nothing".into());
        };
        assert!(matches!(
            shown,
            MobileContactResult::View {
                weekly_limit: None,
                daily_limit: Some(1),
                writable: false,
                ..
            }
        ));
        let Ok((_, Some(_), _)) = project(result(Some(2)), expires, true, None, None) else {
            return Err("a writable page must offer a change".into());
        };
        Ok(())
    }

    #[test]
    fn only_a_message_of_the_assistant_takes_feedback_and_it_never_raises() -> TestResult {
        let id = format!("uia-opening-v1-{}", "ab".repeat(32));
        assert!(matches!(opening("assistant-1"), Err(Status::Denied)));
        let Ok(item) = opening(&id) else {
            return Err("an opening must be accepted".into());
        };
        assert!(matches!(
            about(item.clone(), None, 4),
            AssistantContactAction::Why { message } if message == item
        ));
        assert!(matches!(
            about(item.clone(), Some(MobileContactFeedback::Mute), 4),
            AssistantContactAction::Reduce {
                expected: 4,
                change: AssistantContactChange::Mute {
                    target: AssistantContactTarget::Message { item: found },
                },
            } if found == item
        ));
        assert!(matches!(
            about(item, Some(MobileContactFeedback::LessOften), 4),
            AssistantContactAction::Reduce {
                expected: 4,
                change: AssistantContactChange::LessOften,
            }
        ));
        Ok(())
    }

    #[test]
    fn a_reason_leads_only_to_the_preview_of_an_unmute() -> TestResult {
        let expires: Timestamp = "2026-05-01T10:05:00Z".parse()?;
        let topic = "cd".repeat(32);
        let reason = |can_unmute| -> Result<_, Box<dyn std::error::Error>> {
            Ok(AssistantContactResult::Reason {
                reason: Box::new(AssistantContactReason {
                    message: ItemId::try_from_str(format!("uia-opening-v1-{}", "ab".repeat(32)))?,
                    contact: AssistantContactKind::TopicQuestion,
                    topic: Some(AssistantContactTopic {
                        id: topic.clone(),
                        label: Some("Garden".into()),
                        muted: true,
                        can_unmute,
                    }),
                    source: AssistantContactSource::Memory {
                        label: "Garden".into(),
                        revision: 2,
                    },
                    rule: AssistantContactRule::SingleApproval,
                    policy_revision: 4,
                    sent_at: "2026-05-01T10:00:00Z".parse()?,
                }),
            })
        };
        let Ok((_, Some(state), _)) = project(reason(true)?, expires, true, None, Some(view()))
        else {
            return Err("missing unmute".into());
        };
        let change = MobileContactChange::Unmute {
            topic: topic.clone(),
        };
        assert!(matches!(
            next(MobileContactCommand::Change { change }, state),
            Some(AssistantContactAction::Preview { expected: 4, .. })
        ));
        for (can_unmute, writable) in [(false, true), (true, false)] {
            assert!(matches!(
                project(reason(can_unmute)?, expires, writable, None, Some(view())),
                Ok((_, None, _))
            ));
        }
        Ok(())
    }

    fn topic_changes() -> [(MobileContactChange, AssistantContactTopicsChange); 4] {
        let topic = "cd".repeat(32);
        let label = Some(String::from("Garden"));
        [
            (
                MobileContactChange::AllowTopic {
                    topic: topic.clone(),
                    label: label.clone(),
                },
                AssistantContactTopicsChange::Allow {
                    topic: topic.clone(),
                },
            ),
            (
                MobileContactChange::WithdrawTopic {
                    topic: topic.clone(),
                    label,
                },
                AssistantContactTopicsChange::Withdraw { topic },
            ),
            (
                MobileContactChange::LookBack { setting: None },
                AssistantContactTopicsChange::SetLookBack { setting: None },
            ),
            (
                MobileContactChange::LookBack {
                    setting: Some(MobileContactLookBackSetting {
                        from_minute: 240,
                        time_zone: "Europe/Berlin".into(),
                        with_topics: false,
                    }),
                },
                AssistantContactTopicsChange::SetLookBack {
                    setting: Some(AssistantContactLookBackSetting {
                        from_minute: 240,
                        time_zone: "Europe/Berlin".into(),
                        with_topics: false,
                    }),
                },
            ),
        ]
    }

    #[test]
    fn a_topic_change_is_always_previewed_and_only_from_the_topics() {
        for (change, wire) in topic_changes() {
            let command = MobileContactCommand::Change {
                change: change.clone(),
            };
            assert!(matches!(
                next(command.clone(), Bound::Topics),
                Some(AssistantContactAction::PreviewTopics { expected: 4, change })
                    if change == wire
            ));
            assert!(next(command, view()).is_none());
        }
        let command = MobileContactCommand::Change { change: PERSONAL };
        assert!(next(command, Bound::Topics).is_none());
        assert!(next(MobileContactCommand::Confirm, Bound::Topics).is_none());
    }

    #[test]
    fn a_confirmation_sends_the_previewed_topic_change() -> TestResult {
        let until: Timestamp = "2026-05-01T10:01:30Z".parse()?;
        let expires: Timestamp = "2026-05-01T10:05:00Z".parse()?;
        for (change, wire) in topic_changes() {
            let result = AssistantContactResult::Review {
                review: "ab".repeat(32),
                review_until: until,
                raises: false,
            };
            let Ok((_, Some(state), _)) =
                project(result, expires, true, Some(change.clone()), None)
            else {
                return Err("missing review".into());
            };
            let command = MobileContactCommand::Change { change };
            assert!(next(command, state.clone()).is_none());
            assert!(matches!(
                next(MobileContactCommand::Confirm, state),
                Some(AssistantContactAction::ApplyTopics {
                    expected: 4,
                    change,
                    review,
                    review_until,
                }) if change == wire && review == "ab".repeat(32) && review_until == until
            ));
        }
        Ok(())
    }

    #[test]
    fn an_unknown_look_back_is_not_off_and_read_only_topics_offer_nothing() -> TestResult {
        let result = || AssistantContactResult::Topics {
            topics: Box::new(AssistantContactTopics {
                offers: vec![AssistantContactOffer {
                    id: "cd".repeat(32),
                    label: None,
                    allowed: true,
                    muted: false,
                    can_allow: false,
                    can_withdraw: true,
                }],
                look_back: AssistantContactLookBack::Unknown,
                next: None,
            }),
        };
        let expires: Timestamp = "2026-05-01T10:05:00Z".parse()?;
        let Ok((shown, None, _)) = project(result(), expires, false, None, None) else {
            return Err("read-only topics must offer nothing".into());
        };
        assert!(matches!(
            shown,
            MobileContactResult::Topics {
                look_back: MobileContactLookBack::Unknown,
                writable: false,
                ..
            }
        ));
        assert!(matches!(
            project(result(), expires, true, None, None),
            Ok((_, Some(Bound::Topics), _))
        ));
        Ok(())
    }

    #[test]
    fn only_a_lost_first_read_of_the_topics_means_an_older_host() {
        assert_eq!(
            topics_refused(Status::Unavailable, true),
            Status::Unsupported
        );
        for (status, first) in [
            (Status::Unavailable, false),
            (Status::Busy, true),
            (Status::Revoked, true),
            (Status::Denied, true),
        ] {
            assert_eq!(topics_refused(status, first), status);
        }
    }
}
