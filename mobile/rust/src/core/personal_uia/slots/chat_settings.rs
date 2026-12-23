//! Limits and models of the conversation. The owner reads the settings,
//! previews one change and confirms exactly that preview. The app names a
//! model or an approval only by its position on one page and never supplies a
//! revision, a review token or a request ID. The limits are only shown here.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantChatBudget, AssistantChatBudgetResource,
        AssistantChatBudgetRow, AssistantChatDisclosure, AssistantChatDisclosureKind,
        AssistantChatRoute, AssistantChatSettingsAction, AssistantChatSettingsChange,
        AssistantChatSettingsRefusal, AssistantChatSettingsReply, AssistantChatSettingsRequest,
        AssistantChatSettingsResult, AssistantChatToolClass, AssistantModelChoice,
        AssistantPermissionsRequest, AssistantTurnPurpose, AssistantTurnRestriction,
        AssistantWorkingContext,
    },
    harw_types::{ContentDigest, SessionId},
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

/// Only the conversation right counts here. The right to change is known only
/// to the host, and an older host is noticed only on the first read.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

/// Only the first five can be a default. The others are display only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsPurpose {
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
    Research,
    Recall,
    Execute,
    FollowUp,
    Reflect,
    Report,
    /// Only a message that starts with /setup has it. Never offered.
    Setup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsRestriction {
    ReadOnly,
    NoTools,
    DiscussOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsWorkingContext {
    /// The owner approved none on the host. This is not a switch.
    NotGranted,
    Off,
    On,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsRoute {
    FollowAssistant,
    Model {
        provider: String,
        model: String,
        effort: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsDisclosureKind {
    Persona,
    WorkingContext,
    Memory,
}

/// A standing approval of the owner. It can only be revoked here.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileChatSettingsDisclosure {
    pub kind: MobileChatSettingsDisclosureKind,
    pub purposes: Vec<MobileChatSettingsPurpose>,
    /// None means unknown.
    pub route: Option<MobileChatSettingsRoute>,
    /// None means unknown.
    pub granted_at: Option<String>,
    /// None means until it is revoked.
    pub expires_at: Option<String>,
    /// False for an approval of an earlier state, which is not in use.
    pub current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsResource {
    Tokens,
    WallSeconds,
    /// In millionths of the currency.
    Cost,
    WebRequests,
    Wakes,
    Concurrency,
}

/// None in `limit` means that no limit is set. None in another field means
/// unknown, which is not zero.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileChatSettingsBudgetRow {
    pub resource: MobileChatSettingsResource,
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub reserved: Option<u64>,
    pub remaining: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileChatSettingsBudget {
    /// None means unknown.
    pub resets_at: Option<String>,
    /// None means unknown.
    pub currency: Option<String>,
    pub rows: Vec<MobileChatSettingsBudgetRow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsRefusal {
    ChoiceNotOffered,
    NotGranted,
    NotSupported,
}

/// A group of tools that the assistant may use in its replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatToolClass {
    Status,
    Sessions,
    Web,
    Work,
    Proposals,
    HostFiles,
    HostCommands,
}

#[cfg(feature = "onion")]
impl From<AssistantChatToolClass> for MobileChatToolClass {
    fn from(class: AssistantChatToolClass) -> Self {
        match class {
            AssistantChatToolClass::Status => Self::Status,
            AssistantChatToolClass::Sessions => Self::Sessions,
            AssistantChatToolClass::Web => Self::Web,
            AssistantChatToolClass::Work => Self::Work,
            AssistantChatToolClass::Proposals => Self::Proposals,
            AssistantChatToolClass::HostFiles => Self::HostFiles,
            AssistantChatToolClass::HostCommands => Self::HostCommands,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileChatToolClass> for AssistantChatToolClass {
    fn from(class: MobileChatToolClass) -> Self {
        match class {
            MobileChatToolClass::Status => Self::Status,
            MobileChatToolClass::Sessions => Self::Sessions,
            MobileChatToolClass::Web => Self::Web,
            MobileChatToolClass::Work => Self::Work,
            MobileChatToolClass::Proposals => Self::Proposals,
            MobileChatToolClass::HostFiles => Self::HostFiles,
            MobileChatToolClass::HostCommands => Self::HostCommands,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileChatTool {
    pub kind: MobileChatToolClass,
    pub enabled: bool,
}

/// One change. A model or an approval is its position on the reviewed page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsChange {
    /// None lets the rules of the host choose.
    DefaultPurpose {
        purpose: Option<MobileChatSettingsPurpose>,
    },
    /// None removes this setting.
    Restriction {
        restriction: Option<MobileChatSettingsRestriction>,
    },
    WorkingContext {
        enabled: bool,
    },
    /// Model for newly approved jobs. None follows the assistant.
    WorkerRoute {
        choice: Option<u32>,
    },
    /// None follows the assistant.
    ReflectionRoute {
        choice: Option<u32>,
    },
    RevokeDisclosure {
        index: u32,
    },
    /// Enabled until it is turned off.
    Tool {
        kind: MobileChatToolClass,
        enabled: bool,
    },
}

/// Every step refers to the page of the passed review.
#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobileChatSettingsCommand {
    /// The current settings.
    Load,
    /// Previews one change. It stores nothing.
    Preview { change: MobileChatSettingsChange },
    /// Sends exactly the previewed change once.
    Confirm,
    /// Sends the same request again. The host never stores it twice.
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileChatSettingsResult {
    View {
        /// Zero means that the owner never changed these settings.
        revision: u64,
        /// None means that the rules of the host choose.
        default_purpose: Option<MobileChatSettingsPurpose>,
        restriction: Option<MobileChatSettingsRestriction>,
        working_context: MobileChatSettingsWorkingContext,
        worker: MobileChatSettingsRoute,
        reflection: MobileChatSettingsRoute,
        /// The only models that a change can name.
        choices: Vec<MobileChatSettingsRoute>,
        disclosures: Vec<MobileChatSettingsDisclosure>,
        /// None means that the host reports no limits.
        budget: Option<MobileChatSettingsBudget>,
        /// False if this device may only read.
        writable: bool,
        /// None means that the host reports none, not that all are off.
        tools: Option<Vec<MobileChatTool>>,
    },
    Review {
        /// Approvals that end with this change.
        invalidates: u16,
    },
    Applied {
        revision: u64,
        receipt: String,
        /// The same request had already been stored.
        replayed: bool,
    },
    /// The change has no effect. Nothing was stored.
    Unchanged,
    Refused {
        reason: MobileChatSettingsRefusal,
    },
    /// The settings changed in the meantime. This request stored nothing.
    Changed,
    /// This device may only read.
    Protected,
}

/// Permission for the next step on one page. A preview and an open change are
/// single-use. The page of the settings can be used until it expires.
#[derive(uniffi::Object)]
pub struct MobileChatSettingsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileChatSettingsPage {
    pub status: Status,
    /// Zero for an open change that was possibly sent. Its retry never expires.
    pub valid_for_millis: u64,
    pub result: Option<MobileChatSettingsResult>,
    /// Absent if only a new read can follow.
    pub review: Option<Arc<MobileChatSettingsReview>>,
}

impl MobileChatSettingsPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// One step of the chat settings. Only `Load` starts without a review.
    /// `Confirm` and `Retry` consume the review. After `Unconfirmed` the change
    /// may have been stored: only `Retry` with the returned review may follow.
    /// It sends the identical request, which the host never stores twice.
    pub async fn chat_settings(
        &self,
        command: MobileChatSettingsCommand,
        review: Option<Arc<MobileChatSettingsReview>>,
    ) -> MobileChatSettingsPage {
        #[cfg(feature = "onion")]
        {
            self.step_chat_settings(command, review).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, review);
            MobileChatSettingsPage::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Authority {
    grant: NonZeroU64,
    until: Instant,
    state: Bound,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    /// Models and approvals in the order of the page.
    View {
        expected: u64,
        choices: Vec<AssistantModelChoice>,
        disclosures: Vec<ContentDigest>,
    },
    Reviewed(Attempt),
    /// A confirmed change without an answer.
    Open {
        attempt: Attempt,
        /// It possibly reached the host, so a retry only asks for its outcome.
        sent: bool,
    },
}

/// One change with everything its request needs. The host compares all of it,
/// so a retry must not differ in anything.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Attempt {
    expected: u64,
    change: AssistantChatSettingsChange,
    review: String,
    review_until: Timestamp,
    request_id: String,
}

#[cfg(feature = "onion")]
impl Attempt {
    fn action(&self) -> AssistantChatSettingsAction {
        AssistantChatSettingsAction::Apply {
            expected: self.expected,
            change: self.change.clone(),
            review: self.review.clone(),
            review_until: self.review_until,
            request_id: self.request_id.clone(),
        }
    }
}

/// The exchange behind a command.
#[cfg(feature = "onion")]
enum Step {
    Read(AssistantChatSettingsAction),
    Write { attempt: Attempt, sent: bool },
}

#[cfg(feature = "onion")]
impl Bound {
    /// Only the page that offered a step can give it.
    fn step(self, command: MobileChatSettingsCommand) -> Result<Step, Status> {
        use MobileChatSettingsCommand as Command;
        match (self, command) {
            (
                Self::View {
                    expected,
                    choices,
                    disclosures,
                },
                Command::Preview { change },
            ) => Ok(Step::Read(AssistantChatSettingsAction::Preview {
                expected,
                change: resolve(change, &choices, &disclosures).ok_or(Status::RefreshRequired)?,
            })),
            (Self::Reviewed(attempt), Command::Confirm) => Ok(Step::Write {
                attempt,
                sent: false,
            }),
            (Self::Open { attempt, sent }, Command::Retry) => Ok(Step::Write { attempt, sent }),
            _ => Err(Status::RefreshRequired),
        }
    }
}

/// None for a position outside the page.
#[cfg(feature = "onion")]
fn resolve(
    change: MobileChatSettingsChange,
    choices: &[AssistantModelChoice],
    disclosures: &[ContentDigest],
) -> Option<AssistantChatSettingsChange> {
    use AssistantChatSettingsChange as Host;
    use MobileChatSettingsChange as Change;
    let route = |choice: Option<u32>| {
        Some(match choice {
            None => AssistantChatRoute::FollowAssistant {},
            Some(index) => AssistantChatRoute::Model {
                choice: choices.get(usize::try_from(index).ok()?)?.clone(),
            },
        })
    };
    Some(match change {
        Change::DefaultPurpose { purpose } => Host::DefaultPurpose {
            purpose: purpose.map(Into::into),
        },
        Change::Restriction { restriction } => Host::Restriction {
            restriction: restriction.map(Into::into),
        },
        Change::WorkingContext { enabled } => Host::WorkingContext { enabled },
        Change::WorkerRoute { choice } => Host::WorkerRoute {
            route: route(choice)?,
        },
        Change::ReflectionRoute { choice } => Host::ReflectionRoute {
            route: route(choice)?,
        },
        Change::RevokeDisclosure { index } => Host::RevokeDisclosure {
            reference: *disclosures.get(usize::try_from(index).ok()?)?,
        },
        Change::Tool { kind, enabled } => Host::Tool {
            class: kind.into(),
            enabled,
        },
    })
}

/// The permission read just before the first page already ended the view of a
/// withdrawn grant, so a refused read never does.
#[cfg(feature = "onion")]
fn refused_read(status: Status, first: bool) -> Status {
    match status {
        // Refused before the request, so the host does not have the function.
        Status::Denied if first => Status::Unsupported,
        Status::Revoked if first => Status::Unavailable,
        Status::Revoked => Status::RefreshRequired,
        status => status,
    }
}

/// The host can still refuse after it stored the change. An attempt that was
/// possibly sent before stays open, whatever its retry reports.
#[cfg(feature = "onion")]
fn lost(status: Status, sent: bool) -> Status {
    match status {
        _ if sent => Status::Unconfirmed,
        Status::Revoked | Status::Denied | Status::Busy => Status::Unconfirmed,
        status => status,
    }
}

/// The host can answer `Protected` before it looks for a stored request, so
/// that says nothing about an attempt that was possibly sent before.
#[cfg(feature = "onion")]
fn settles(result: &AssistantChatSettingsResult, sent: bool) -> bool {
    !(sent && matches!(result, AssistantChatSettingsResult::Protected {}))
}

/// How long an unsent change stays valid, counted from the start of the call
/// like every other page. Zero once its review has expired.
#[cfg(feature = "onion")]
fn unsent_millis(until: Instant, started: Instant, now: Instant) -> u64 {
    if now >= until {
        return 0;
    }
    u64::try_from(until.saturating_duration_since(started).as_millis()).unwrap_or_default()
}

/// What the page shows and what may follow it. The reply was already checked
/// against its request.
#[cfg(feature = "onion")]
fn project(
    result: AssistantChatSettingsResult,
    current: u64,
    writable: bool,
    previewed: Option<(u64, AssistantChatSettingsChange)>,
) -> Result<(MobileChatSettingsResult, Option<Bound>), Status> {
    use AssistantChatSettingsResult as Host;
    use MobileChatSettingsResult as Shown;
    Ok(match result {
        Host::View {
            default_purpose,
            restriction,
            working_context,
            worker,
            reflection,
            choices,
            disclosures,
            budget,
            tools,
        } => {
            let next = writable.then(|| Bound::View {
                expected: current,
                choices: choices.clone(),
                disclosures: disclosures.iter().map(|row| row.reference).collect(),
            });
            let shown = Shown::View {
                revision: current,
                default_purpose: default_purpose.map(Into::into),
                restriction: restriction.map(Into::into),
                working_context: working_context.into(),
                worker: worker.into(),
                reflection: reflection.into(),
                choices: choices.into_iter().map(Into::into).collect(),
                disclosures: disclosures.into_iter().map(Into::into).collect(),
                budget: budget.map(|budget| (*budget).into()),
                writable,
                tools: tools.map(|tools| {
                    tools
                        .into_iter()
                        .map(|tool| MobileChatTool {
                            kind: tool.class.into(),
                            enabled: tool.enabled,
                        })
                        .collect()
                }),
            };
            (shown, next)
        }
        Host::Review {
            review,
            review_until,
            invalidates,
        } => {
            let (expected, change) = previewed.ok_or(Status::Unavailable)?;
            let next = Bound::Reviewed(Attempt {
                expected,
                change,
                review,
                review_until,
                // Made once for this preview and never again.
                request_id: SessionId::new().as_str().to_owned(),
            });
            (Shown::Review { invalidates }, Some(next))
        }
        Host::Applied {
            revision,
            receipt,
            replayed,
        } => (
            Shown::Applied {
                revision,
                receipt: receipt.to_string(),
                replayed,
            },
            None,
        ),
        Host::Unchanged {} => (Shown::Unchanged, None),
        Host::Refused { reason } => (
            Shown::Refused {
                reason: reason.into(),
            },
            None,
        ),
        Host::Conflict {} => (Shown::Changed, None),
        Host::Protected {} => (Shown::Protected, None),
    })
}

#[cfg(feature = "onion")]
impl MobileChatSettingsReview {
    /// A change is taken out before any suspension. The page of the settings
    /// stays, so another preview needs no new read.
    fn open(&self) -> Option<Authority> {
        let mut slot = self.page.lock().ok()?;
        let single = matches!(
            slot.as_ref()?.state,
            Bound::Reviewed(_) | Bound::Open { .. }
        );
        if single { slot.take() } else { slot.clone() }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn step_chat_settings(
        &self,
        command: MobileChatSettingsCommand,
        reviewed: Option<Arc<MobileChatSettingsReview>>,
    ) -> MobileChatSettingsPage {
        let started = Instant::now();
        let Some(review) = reviewed else {
            return match command {
                MobileChatSettingsCommand::Load => self
                    .load_chat_settings(started)
                    .await
                    .unwrap_or_else(MobileChatSettingsPage::missing),
                _ => MobileChatSettingsPage::missing(Status::RefreshRequired),
            };
        };
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return MobileChatSettingsPage::missing(Status::RefreshRequired);
        }
        let Some(saved) = review.open() else {
            return MobileChatSettingsPage::missing(Status::RefreshRequired);
        };
        // Only a lookup may follow, also after the review has expired.
        let sent = matches!(saved.state, Bound::Open { sent: true, .. });
        let unsettled = sent.then(|| saved.clone());
        let Authority {
            grant,
            until,
            state,
        } = saved;
        let live = self.reader.current() && (sent || started < until);
        let step = if live {
            state.step(command)
        } else {
            Err(Status::RefreshRequired)
        };
        match (step, unsettled) {
            (Err(_), Some(open)) => self.chat_settings_open(started, Status::Unconfirmed, open),
            (Err(status), None) => MobileChatSettingsPage::missing(status),
            (Ok(Step::Read(action)), _) => self
                .read_chat_settings(started, grant, until, action)
                .await
                .unwrap_or_else(MobileChatSettingsPage::missing),
            (Ok(Step::Write { attempt, sent }), _) => {
                self.apply_chat_settings(started, grant, until, attempt, sent)
                    .await
            }
        }
    }

    fn chat_settings_request(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantChatSettingsAction,
    ) -> AssistantChatSettingsRequest {
        AssistantChatSettingsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        }
    }

    async fn load_chat_settings(&self, started: Instant) -> Result<MobileChatSettingsPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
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
        let required = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        if !required
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(budget);
        let grant = permissions.grant_revision;
        let all = AssistantChatSettingsAction::InspectAll {};
        match self.read_chat_settings(started, grant, until, all).await {
            // An older host refuses the form that names every tool class.
            // Neither read changes anything there.
            Err(Status::Unavailable) => {
                let known = AssistantChatSettingsAction::Inspect {};
                self.read_chat_settings(started, grant, until, known).await
            }
            page => page,
        }
    }

    /// One read or preview. It stores nothing and is never repeated here.
    async fn read_chat_settings(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        action: AssistantChatSettingsAction,
    ) -> Result<MobileChatSettingsPage, Status> {
        let first = matches!(
            action,
            AssistantChatSettingsAction::Inspect {} | AssistantChatSettingsAction::InspectAll {}
        );
        let previewed = match &action {
            AssistantChatSettingsAction::Preview { expected, change } => {
                Some((*expected, change.clone()))
            }
            _ => None,
        };
        let request = self.chat_settings_request(grant, action);
        request.validate().map_err(|_| Status::Denied)?;
        let reply = self
            .exchange_chat_settings(request, (false, Some(until)))
            .await
            .map_err(|status| refused_read(status, first))?;
        let page = self.chat_settings_page(started, reply, previewed)?;
        if page.valid_for_millis == 0 {
            return Err(Status::RefreshRequired);
        }
        Ok(page)
    }

    /// Sends one confirmed change once, or asks again for its outcome.
    async fn apply_chat_settings(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        attempt: Attempt,
        sent: bool,
    ) -> MobileChatSettingsPage {
        let open = |status, sent| {
            self.chat_settings_open(
                started,
                status,
                Authority {
                    grant,
                    until,
                    state: Bound::Open {
                        attempt: attempt.clone(),
                        sent,
                    },
                },
            )
        };
        let request = self.chat_settings_request(grant, attempt.action());
        if request.validate().is_err() {
            return if sent {
                open(Status::Unconfirmed, true)
            } else {
                MobileChatSettingsPage::missing(Status::Denied)
            };
        }
        let operation = (true, (!sent).then_some(until));
        match self.exchange_chat_settings(request, operation).await {
            Ok(reply) if settles(&reply.result, sent) => self
                .chat_settings_page(started, reply, None)
                .unwrap_or_else(|_| open(Status::Unconfirmed, true)),
            Ok(_) => open(Status::Unconfirmed, true),
            Err(status) => match lost(status, sent) {
                Status::Unconfirmed => open(Status::Unconfirmed, true),
                // The connection failed, so nothing was sent.
                Status::Unavailable => open(Status::Unavailable, false),
                status => MobileChatSettingsPage::missing(status),
            },
        }
    }

    /// A page whose time is already over is valid for zero milliseconds and
    /// has no review.
    fn chat_settings_page(
        &self,
        started: Instant,
        reply: AssistantChatSettingsReply,
        previewed: Option<(u64, AssistantChatSettingsChange)>,
    ) -> Result<MobileChatSettingsPage, Status> {
        let AssistantChatSettingsReply {
            grant_revision,
            settings_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let expires = match &result {
            AssistantChatSettingsResult::Review { review_until, .. } => {
                expires_at.min(*review_until)
            }
            _ => expires_at,
        };
        let (result, next) = project(result, settings_revision, writable, previewed)?;
        let valid = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid);
        let live = Instant::now() < until && self.reader.current();
        Ok(MobileChatSettingsPage {
            status: Status::Ready,
            valid_for_millis: if live { valid } else { 0 },
            result: Some(result),
            review: next.filter(|_| live).map(|state| {
                self.chat_settings_review(Authority {
                    grant: grant_revision,
                    until,
                    state,
                })
            }),
        })
    }

    /// Keeps a confirmed change without an answer for its retry.
    fn chat_settings_open(
        &self,
        started: Instant,
        status: Status,
        open: Authority,
    ) -> MobileChatSettingsPage {
        let sent = matches!(open.state, Bound::Open { sent: true, .. });
        let valid = if sent {
            0
        } else {
            unsent_millis(open.until, started, Instant::now())
        };
        MobileChatSettingsPage {
            valid_for_millis: valid,
            review: (sent || valid > 0).then(|| self.chat_settings_review(open)),
            ..MobileChatSettingsPage::missing(status)
        }
    }

    fn chat_settings_review(&self, page: Authority) -> Arc<MobileChatSettingsReview> {
        Arc::new(MobileChatSettingsReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(page)),
        })
    }
}

#[cfg(feature = "onion")]
macro_rules! projection {
    ($from:ident, $to:ident, $($variant:ident),+) => {
        impl From<$from> for $to {
            fn from(item: $from) -> Self {
                match item { $($from::$variant => Self::$variant),+ }
            }
        }
    };
}

/// Both directions of the values that the app can also choose.
#[cfg(feature = "onion")]
macro_rules! mirrored {
    ($host:ident, $app:ident, $($variant:ident),+) => {
        projection!($host, $app, $($variant),+);
        projection!($app, $host, $($variant),+);
    };
}

#[cfg(feature = "onion")]
mirrored!(
    AssistantTurnPurpose,
    MobileChatSettingsPurpose,
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
    Research,
    Recall,
    Execute,
    FollowUp,
    Reflect,
    Report,
    Setup
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantTurnRestriction,
    MobileChatSettingsRestriction,
    ReadOnly,
    NoTools,
    DiscussOnly
);
#[cfg(feature = "onion")]
projection!(
    AssistantWorkingContext,
    MobileChatSettingsWorkingContext,
    NotGranted,
    Off,
    On
);
#[cfg(feature = "onion")]
projection!(
    AssistantChatDisclosureKind,
    MobileChatSettingsDisclosureKind,
    Persona,
    WorkingContext,
    Memory
);
#[cfg(feature = "onion")]
projection!(
    AssistantChatBudgetResource,
    MobileChatSettingsResource,
    Tokens,
    WallSeconds,
    Cost,
    WebRequests,
    Wakes,
    Concurrency
);
#[cfg(feature = "onion")]
projection!(
    AssistantChatSettingsRefusal,
    MobileChatSettingsRefusal,
    ChoiceNotOffered,
    NotGranted,
    NotSupported
);

#[cfg(feature = "onion")]
impl From<AssistantModelChoice> for MobileChatSettingsRoute {
    fn from(item: AssistantModelChoice) -> Self {
        Self::Model {
            provider: item.provider,
            model: item.model,
            effort: item.effort,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantChatRoute> for MobileChatSettingsRoute {
    fn from(item: AssistantChatRoute) -> Self {
        match item {
            AssistantChatRoute::FollowAssistant {} => Self::FollowAssistant,
            AssistantChatRoute::Model { choice } => choice.into(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantChatDisclosure> for MobileChatSettingsDisclosure {
    fn from(item: AssistantChatDisclosure) -> Self {
        Self {
            kind: item.kind.into(),
            purposes: item.purposes.into_iter().map(Into::into).collect(),
            route: item.route.map(Into::into),
            granted_at: item.granted_at.map(|time| time.to_string()),
            expires_at: item.expires_at.map(|time| time.to_string()),
            current: item.current,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantChatBudgetRow> for MobileChatSettingsBudgetRow {
    fn from(item: AssistantChatBudgetRow) -> Self {
        Self {
            resource: item.resource.into(),
            limit: item.limit,
            used: item.used,
            reserved: item.reserved,
            remaining: item.remaining,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantChatBudget> for MobileChatSettingsBudget {
    fn from(item: AssistantChatBudget) -> Self {
        Self {
            resets_at: item.resets_at.map(|time| time.to_string()),
            currency: item.currency,
            rows: item.rows.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use MobileChatSettingsChange as Change;
    use MobileChatSettingsCommand as Command;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn choice(model: &str) -> AssistantModelChoice {
        AssistantModelChoice {
            provider: "p".into(),
            model: model.into(),
            effort: None,
        }
    }

    fn view() -> Bound {
        Bound::View {
            expected: 3,
            choices: vec![choice("a"), choice("b")],
            disclosures: vec![ContentDigest::of(b"first")],
        }
    }

    fn attempt() -> Attempt {
        Attempt {
            expected: 3,
            change: AssistantChatSettingsChange::WorkingContext { enabled: false },
            review: "cd".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
            request_id: "request-1".into(),
        }
    }

    fn result(value: Value) -> serde_json::Result<AssistantChatSettingsResult> {
        serde_json::from_value(value)
    }

    fn refreshes(state: Bound, command: Command) -> bool {
        matches!(state.step(command), Err(Status::RefreshRequired))
    }

    #[test]
    fn a_position_names_exactly_the_shown_model_or_approval() -> TestResult {
        let step = view().step(Command::Preview {
            change: Change::WorkerRoute { choice: Some(1) },
        });
        let Ok(Step::Read(AssistantChatSettingsAction::Preview {
            expected: 3,
            change:
                AssistantChatSettingsChange::WorkerRoute {
                    route: AssistantChatRoute::Model { choice: named },
                },
        })) = step
        else {
            return Err("no preview".into());
        };
        assert!(named == choice("b"));
        assert!(matches!(
            view().step(Command::Preview {
                change: Change::RevokeDisclosure { index: 0 }
            }),
            Ok(Step::Read(AssistantChatSettingsAction::Preview {
                change: AssistantChatSettingsChange::RevokeDisclosure { reference },
                ..
            })) if reference == ContentDigest::of(b"first")
        ));
        for change in [
            Change::WorkerRoute { choice: Some(2) },
            Change::ReflectionRoute {
                choice: Some(u32::MAX),
            },
            Change::RevokeDisclosure { index: 1 },
        ] {
            assert!(refreshes(view(), Command::Preview { change }));
        }
        Ok(())
    }

    #[test]
    fn each_page_permits_only_its_own_steps() {
        for command in [Command::Load, Command::Confirm, Command::Retry] {
            assert!(refreshes(view(), command));
        }
        assert!(refreshes(Bound::Reviewed(attempt()), Command::Retry));
        let open = Bound::Open {
            attempt: attempt(),
            sent: true,
        };
        assert!(refreshes(open, Command::Confirm));
    }

    #[test]
    fn a_retry_repeats_the_confirmed_request_exactly() -> TestResult {
        let Ok(Step::Write { attempt, sent }) = Bound::Reviewed(attempt()).step(Command::Confirm)
        else {
            return Err("no change".into());
        };
        assert!(!sent);
        let first = attempt.action();
        let open = Bound::Open {
            attempt,
            sent: true,
        };
        let Ok(Step::Write { attempt, sent }) = open.step(Command::Retry) else {
            return Err("no retry".into());
        };
        assert!(sent && attempt.action() == first);
        assert!(matches!(
            first,
            AssistantChatSettingsAction::Apply { request_id, .. } if request_id == "request-1"
        ));
        Ok(())
    }

    #[test]
    fn a_change_is_taken_once_and_the_settings_stay() {
        let review = |state| MobileChatSettingsReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                until: Instant::now(),
                state,
            })),
        };
        let page = review(view());
        assert!(page.open().is_some() && page.open().is_some());
        let single = review(Bound::Reviewed(attempt()));
        assert!(single.open().is_some() && single.open().is_none());
    }

    #[test]
    fn a_possibly_sent_change_stays_open_whatever_a_retry_reports() -> TestResult {
        for status in [
            Status::Unsupported,
            Status::Denied,
            Status::Revoked,
            Status::Busy,
            Status::Unavailable,
            Status::RefreshRequired,
        ] {
            assert_eq!(lost(status, true), Status::Unconfirmed);
        }
        assert_eq!(lost(Status::Revoked, false), Status::Unconfirmed);
        assert_eq!(lost(Status::Unavailable, false), Status::Unavailable);
        let protected = result(json!({"kind": "protected"}))?;
        assert!(settles(&protected, false) && !settles(&protected, true));
        assert!(settles(&result(json!({"kind": "conflict"}))?, true));
        Ok(())
    }

    #[test]
    fn unknown_use_is_never_zero_and_a_reader_gets_no_next_step() -> TestResult {
        let settings = json!({
            "kind": "view", "working_context": "not_granted",
            "worker": {"kind": "follow_assistant"},
            "reflection": {"kind": "model", "choice": {"provider": "p", "model": "a"}},
            "choices": [{"provider": "p", "model": "a"}], "disclosures": [],
            "budget": {"rows": [{"resource": "cost", "limit": 5_000_000}]},
        });
        for writable in [true, false] {
            let (shown, next) =
                project(result(settings.clone())?, 0, writable, None).map_err(|_| "view")?;
            let MobileChatSettingsResult::View {
                default_purpose: None,
                restriction: None,
                worker: MobileChatSettingsRoute::FollowAssistant,
                reflection,
                choices,
                budget: Some(budget),
                ..
            } = shown
            else {
                return Err("no view".into());
            };
            assert_eq!(reflection, choices[0]);
            assert!(budget.resets_at.is_none() && budget.currency.is_none());
            let row = &budget.rows[0];
            assert_eq!(row.limit, Some(5_000_000));
            assert!(row.used.is_none() && row.reserved.is_none() && row.remaining.is_none());
            assert_eq!(next.is_some(), writable);
        }
        Ok(())
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn the_settings_need_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit
        .chat_settings(MobileChatSettingsCommand::Load, None)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.review.is_none());
}
