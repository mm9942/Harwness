//! When and how the assistant may reach out. Less contact applies at once.
//! More contact needs a host preview and a separate confirmation. The app never
//! supplies a revision or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantContactAction, AssistantContactChange, AssistantContactMode,
        AssistantContactReply, AssistantContactRequest, AssistantContactResult,
        AssistantContactView, AssistantPermissionsRequest,
    },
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactChange {
    Mode { mode: MobileContactMode },
    Research { enabled: bool },
    Interval { hours: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContactCommand {
    Inspect,
    /// Applies less contact at once and previews more contact.
    Change { change: MobileContactChange },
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
    /// Only `Inspect` starts without a review. Any other command consumes the
    /// review of the page before, even if it fails.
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
    Reviewed {
        change: MobileContactChange,
        review: String,
        review_until: Timestamp,
    },
}

#[cfg(feature = "onion")]
impl MobileContactChange {
    fn raises(self, mode: MobileContactMode, research: bool, hours: u16) -> bool {
        let rank = |mode| match mode {
            MobileContactMode::Off => 0,
            MobileContactMode::FollowUps => 1,
            MobileContactMode::Personal => 2,
        };
        match self {
            Self::Mode { mode: next } => rank(next) > rank(mode),
            Self::Research { enabled } => enabled && !research,
            Self::Interval { hours: next } => next < hours,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileContactChange> for AssistantContactChange {
    fn from(item: MobileContactChange) -> Self {
        match item {
            MobileContactChange::Mode { mode } => Self::SetMode {
                mode: match mode {
                    MobileContactMode::Off => AssistantContactMode::Off,
                    MobileContactMode::FollowUps => AssistantContactMode::FollowUps,
                    MobileContactMode::Personal => AssistantContactMode::Personal,
                },
            },
            MobileContactChange::Research { enabled } => Self::SetResearch { enabled },
            MobileContactChange::Interval { hours } => Self::SetInterval { hours },
        }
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
            ) => Ok(if change.raises(mode, research, hours) {
                let action = AssistantContactAction::Preview {
                    expected,
                    change: change.into(),
                };
                (action, Some(change))
            } else {
                let action = AssistantContactAction::Reduce {
                    expected,
                    change: change.into(),
                };
                (action, None)
            }),
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                MobileContactCommand::Confirm,
            ) => {
                let action = AssistantContactAction::Apply {
                    expected,
                    change: change.into(),
                    review,
                    review_until,
                };
                Ok((action, None))
            }
            _ => Err(Status::RefreshRequired),
        }
    }
}

#[cfg(feature = "onion")]
fn count(rows: usize) -> u32 {
    u32::try_from(rows).unwrap_or(u32::MAX)
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantContactResult,
    expires: Timestamp,
    writable: bool,
    preview: Option<MobileContactChange>,
) -> Result<(MobileContactResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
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
                change,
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
        // No command here asks for the reason of a message.
        AssistantContactResult::Reason { .. } => return Err(Status::Unavailable),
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
        let (grant_revision, sharing_revision, until, action, preview) = match reviewed {
            None if command == MobileContactCommand::Inspect => {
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
                let budget = valid_interval(permissions.checked_at, permissions.expires_at)
                    .min(LEASE_MILLIS);
                (
                    permissions.grant_revision,
                    None,
                    started + Duration::from_millis(budget),
                    AssistantContactAction::Inspect { after: None },
                    None,
                )
            }
            Some(review) if review.reader.ptr_eq(&Arc::downgrade(&self.reader)) => {
                // Single use. Taken before any suspension.
                let saved = review.take(started)?;
                let (action, preview) = saved.state.action(command, saved.expected)?;
                (
                    saved.grant,
                    Some(saved.sharing),
                    saved.until,
                    action,
                    preview,
                )
            }
            _ => return Err(Status::RefreshRequired),
        };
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
        let AssistantContactReply {
            grant_revision,
            sharing_revision,
            policy_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = self
            .exchange_contact(request, (writing, Some(until)))
            .await
            .map_err(|status| {
                // The host can still answer these after it stored the change.
                match status {
                    Status::Revoked | Status::Denied | Status::Busy if writing => {
                        Status::Unconfirmed
                    }
                    status => status,
                }
            })?;
        let (result, next, expires) = project(result, expires_at, writable, preview)?;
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
        ] {
            assert!(matches!(
                next(MobileContactCommand::Change { change }, view()),
                Some(AssistantContactAction::Preview { expected: 4, .. })
            ));
        }
        for command in [MobileContactCommand::Inspect, MobileContactCommand::Confirm] {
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
        assert!(project(result.clone(), expires, true, None).is_err());
        let Ok((shown, Some(state), end)) = project(result, expires, true, Some(PERSONAL)) else {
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
        let Ok((shown, None, _)) = project(result(None), expires, false, None) else {
            return Err("a read-only page must offer nothing".into());
        };
        assert!(matches!(
            shown,
            MobileContactResult::View { weekly_limit: None, daily_limit: Some(1), writable: false, .. }
        ));
        let Ok((_, Some(_), _)) = project(result(Some(2)), expires, true, None) else {
            return Err("a writable page must offer a change".into());
        };
        Ok(())
    }
}
