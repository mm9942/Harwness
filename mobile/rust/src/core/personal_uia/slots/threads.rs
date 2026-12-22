//! Separate named conversations with one assistant. The owner reads the list,
//! previews one change and confirms exactly that preview. The app names a
//! conversation in a change only by its position in the loaded list and never
//! supplies a revision, a review token or a request ID. A thread ID is a
//! selection and a local storage key and grants nothing. A missing ID always
//! means the main conversation.

use super::super::{
    MobileError, MobilePersonalUiaConversationPage, MobilePersonalUiaReceipt,
    MobilePersonalUiaSettingsStatus as Status, unavailable,
};
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantPermissionsRequest, AssistantThreadChange, AssistantThreadId,
        AssistantThreadRefusal, AssistantThreadRow, AssistantThreadsAction, AssistantThreadsReply,
        AssistantThreadsRequest, AssistantThreadsResult,
    },
    harw_types::{SessionId, ThreadId},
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

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileThreadRow {
    /// None is the main conversation. The ID is a selection and a local
    /// storage key and grants nothing.
    pub thread: Option<String>,
    /// None for the main conversation.
    pub name: Option<String>,
    /// None means unknown.
    pub created_at: Option<String>,
    /// None means unknown, not that there is no message.
    pub last_message_at: Option<String>,
    pub archived: bool,
}

/// An index is a position in all rows loaded so far.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileThreadChange {
    Create {
        name: String,
    },
    Rename {
        index: u32,
        name: String,
    },
    /// Archiving hides a conversation and deletes nothing.
    SetArchived {
        index: u32,
        archived: bool,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileThreadsCommand {
    /// A new list, with or without the archived conversations.
    Load {
        archived: bool,
    },
    /// The next rows of the same list.
    More,
    Preview {
        change: MobileThreadChange,
    },
    /// Consumes a preview.
    Confirm,
    /// Consumes a change without an answer and asks with the identical request.
    Retry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileThreadRefusal {
    TooMany,
    Unknown,
    Archived,
    /// The name was refused on this device and never left it.
    Name,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileThreadsResult {
    View {
        /// All rows loaded so far. The first one is the main conversation.
        rows: Vec<MobileThreadRow>,
        /// Last selection of this device. None is the main conversation.
        active: Option<String>,
        more: bool,
        writable: bool,
    },
    Review,
    Applied {
        row: MobileThreadRow,
        /// The host had already stored exactly this request.
        replayed: bool,
    },
    Refused {
        reason: MobileThreadRefusal,
    },
    /// The list or the conversation has changed since it was read.
    Changed,
    /// This device may read but not write here.
    Protected,
}

/// Permission for the next step on one page. A preview and an open change are
/// single-use. The list can be used until it expires.
#[derive(uniffi::Object)]
pub struct MobileThreadsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileThreadsPage {
    pub status: Status,
    /// Zero for an open change that was possibly sent. Its retry never expires.
    pub valid_for_millis: u64,
    pub result: Option<MobileThreadsResult>,
    /// Absent if only a new read can follow.
    pub review: Option<Arc<MobileThreadsReview>>,
}

impl MobileThreadsPage {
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
    /// One step of the conversations. Only `Load` starts without a review.
    /// `Confirm` and `Retry` consume the review. After `Unconfirmed` the change
    /// may have been stored: only `Retry` with the returned review may follow.
    /// It sends the identical request, which the host never stores twice.
    pub async fn conversation_threads(
        &self,
        command: MobileThreadsCommand,
        review: Option<Arc<MobileThreadsReview>>,
    ) -> MobileThreadsPage {
        #[cfg(feature = "onion")]
        {
            self.step_threads(command, review).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, review);
            MobileThreadsPage::missing(Status::Unsupported)
        }
    }

    /// Moves only the pointer to the last conversation of this device. None is
    /// the main conversation. The same choice may be sent again.
    pub async fn remember_thread(&self, thread: Option<String>) -> Status {
        #[cfg(feature = "onion")]
        {
            self.select_thread(thread)
                .await
                .unwrap_or_else(|status| status)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = thread;
            Status::Unsupported
        }
    }

    /// One page of a named conversation. It never answers with a page of the
    /// main conversation.
    pub async fn thread_conversation(
        &self,
        thread: String,
        older: bool,
    ) -> Result<MobilePersonalUiaConversationPage, MobileError> {
        #[cfg(feature = "onion")]
        {
            let thread = thread_id(&thread).ok_or_else(unavailable)?;
            self.read_page_in(older, true, None, Some(thread)).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (thread, older);
            Err(unavailable())
        }
    }

    /// The assistant of this visit as a local storage key, never a grant.
    pub fn conversation_owner(&self) -> Option<String> {
        #[cfg(feature = "onion")]
        {
            self.reader
                .current()
                .then(|| self.reader.expected.key.instance_id.as_str().to_owned())
        }
        #[cfg(not(feature = "onion"))]
        None
    }
}

#[uniffi::export]
impl MobilePersonalUiaReceipt {
    /// The named conversation of this message. None is the main conversation.
    pub fn thread(&self) -> Option<String> {
        #[cfg(feature = "onion")]
        {
            self.thread
                .as_ref()
                .map(|thread| thread.as_str().to_owned())
        }
        #[cfg(not(feature = "onion"))]
        None
    }
}

/// None unless the text is a complete thread ID.
#[cfg(feature = "onion")]
pub(super) fn thread_id(thread: &str) -> Option<ThreadId> {
    let thread = AssistantThreadId::parse(thread).ok()?;
    ThreadId::try_from_str(thread.as_str()).ok()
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
    View(Listing),
    Reviewed(Attempt),
    /// A confirmed change without an answer.
    Open {
        attempt: Attempt,
        /// It possibly reached the host, so a retry only asks for its outcome.
        sent: bool,
    },
}

/// All pages of one list read so far.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Listing {
    /// Whether the archived conversations were asked for as well.
    archived: bool,
    /// ID and own revision of each row, in the order of `shown`.
    rows: Vec<(Option<AssistantThreadId>, u64)>,
    shown: Vec<MobileThreadRow>,
    active: Option<AssistantThreadId>,
    /// Revision of the whole list.
    revision: u64,
    next: Option<u16>,
    writable: bool,
}

#[cfg(feature = "onion")]
impl Listing {
    fn new(archived: bool) -> Self {
        Self {
            archived,
            rows: Vec::new(),
            shown: Vec::new(),
            active: None,
            revision: 0,
            next: None,
            writable: false,
        }
    }

    /// None for the main conversation and for a position outside the list.
    fn named(&self, index: u32) -> Option<(AssistantThreadId, u64)> {
        let (thread, revision) = self.rows.get(usize::try_from(index).ok()?)?;
        Some((thread.clone()?, *revision))
    }

    fn resolve(&self, change: MobileThreadChange) -> Option<AssistantThreadChange> {
        Some(match change {
            MobileThreadChange::Create { name } => AssistantThreadChange::Create { name },
            MobileThreadChange::Rename { index, name } => {
                let (thread, expected) = self.named(index)?;
                AssistantThreadChange::Rename {
                    thread,
                    expected,
                    name,
                }
            }
            MobileThreadChange::SetArchived { index, archived } => {
                let (thread, expected) = self.named(index)?;
                AssistantThreadChange::SetArchived {
                    thread,
                    expected,
                    archived,
                }
            }
        })
    }

    /// A conversation that appears twice means the pages do not fit together.
    fn append(mut self, rows: Vec<AssistantThreadRow>) -> Result<Self, Status> {
        for row in rows {
            if self.rows.iter().any(|(thread, _)| *thread == row.thread) {
                return Err(Status::RefreshRequired);
            }
            self.rows.push((row.thread.clone(), row.revision));
            self.shown.push(row.into());
        }
        Ok(self)
    }
}

/// One change with everything its request needs. The host compares all of it,
/// so a retry must not differ in anything.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Attempt {
    change: AssistantThreadChange,
    review: String,
    review_until: Timestamp,
    request_id: String,
}

#[cfg(feature = "onion")]
impl Attempt {
    fn action(&self) -> AssistantThreadsAction {
        AssistantThreadsAction::Apply {
            change: self.change.clone(),
            review: self.review.clone(),
            review_until: self.review_until,
            request_id: self.request_id.clone(),
        }
    }
}

/// One read, with what its answer is joined to.
#[cfg(feature = "onion")]
enum Question {
    Page { listing: Listing, offset: u16 },
    Preview(AssistantThreadChange),
}

#[cfg(feature = "onion")]
impl Question {
    fn action(&self) -> AssistantThreadsAction {
        match self {
            Self::Page { listing, offset } => AssistantThreadsAction::List {
                archived: listing.archived,
                offset: *offset,
                expected: (*offset > 0).then_some(listing.revision),
            },
            Self::Preview(change) => AssistantThreadsAction::Preview {
                change: change.clone(),
            },
        }
    }

    fn first(&self) -> bool {
        matches!(self, Self::Page { offset: 0, .. })
    }

    /// Everything else in such a request comes from the host.
    fn names(&self) -> bool {
        matches!(
            self,
            Self::Preview(
                AssistantThreadChange::Create { .. } | AssistantThreadChange::Rename { .. }
            )
        )
    }
}

/// The exchange behind a command.
#[cfg(feature = "onion")]
enum Step {
    Read(Question),
    Write { attempt: Attempt, sent: bool },
}

#[cfg(feature = "onion")]
impl Bound {
    /// Only the page that offered a step can give it.
    fn step(self, command: MobileThreadsCommand) -> Result<Step, Status> {
        use MobileThreadsCommand as Command;
        match (self, command) {
            (Self::View(listing), Command::More) => {
                let offset = listing.next.ok_or(Status::RefreshRequired)?;
                Ok(Step::Read(Question::Page { listing, offset }))
            }
            (Self::View(listing), Command::Preview { change }) => {
                if !listing.writable {
                    return Err(Status::Denied);
                }
                let change = listing.resolve(change).ok_or(Status::RefreshRequired)?;
                Ok(Step::Read(Question::Preview(change)))
            }
            (Self::Reviewed(attempt), Command::Confirm) => Ok(Step::Write {
                attempt,
                sent: false,
            }),
            (Self::Open { attempt, sent }, Command::Retry) => Ok(Step::Write { attempt, sent }),
            _ => Err(Status::RefreshRequired),
        }
    }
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
fn settles(result: &AssistantThreadsResult, sent: bool) -> bool {
    !(sent && matches!(result, AssistantThreadsResult::Protected {}))
}

/// The choice of the last conversation. A refusal needs a new list.
#[cfg(feature = "onion")]
fn selected(result: &AssistantThreadsResult) -> Status {
    match result {
        AssistantThreadsResult::Selected { .. } => Status::Applied,
        AssistantThreadsResult::Refused { .. } => Status::RefreshRequired,
        AssistantThreadsResult::Protected {} => Status::Denied,
        _ => Status::Unavailable,
    }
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
/// against its request. `asked` is None for a confirmed change.
#[cfg(feature = "onion")]
fn project(
    result: AssistantThreadsResult,
    revision: u64,
    writable: bool,
    asked: Option<Question>,
) -> Result<(MobileThreadsResult, Option<Bound>), Status> {
    use AssistantThreadsResult as Host;
    use MobileThreadsResult as Shown;
    Ok(match result {
        Host::View {
            rows,
            next_offset,
            active,
        } => {
            let Some(Question::Page { listing, .. }) = asked else {
                return Err(Status::Unavailable);
            };
            let listing = Listing {
                active,
                revision,
                next: next_offset,
                writable,
                ..listing.append(rows)?
            };
            let shown = Shown::View {
                rows: listing.shown.clone(),
                active: listing
                    .active
                    .as_ref()
                    .map(|thread| thread.as_str().to_owned()),
                more: listing.next.is_some(),
                writable,
            };
            let next = (writable || listing.next.is_some()).then_some(Bound::View(listing));
            (shown, next)
        }
        Host::Review {
            review,
            review_until,
        } => {
            let Some(Question::Preview(change)) = asked else {
                return Err(Status::Unavailable);
            };
            let next = Bound::Reviewed(Attempt {
                change,
                review,
                review_until,
                // Made once for this preview and never again.
                request_id: SessionId::new().as_str().to_owned(),
            });
            (Shown::Review, Some(next))
        }
        Host::Applied { row, replayed } => (
            Shown::Applied {
                row: row.into(),
                replayed,
            },
            None,
        ),
        Host::Refused { reason } => (
            Shown::Refused {
                reason: reason.into(),
            },
            None,
        ),
        Host::Conflict {} => (Shown::Changed, None),
        Host::Protected {} => (Shown::Protected, None),
        // Only `remember_thread` asks for a selection.
        Host::Selected { .. } => return Err(Status::Unavailable),
    })
}

#[cfg(feature = "onion")]
impl MobileThreadsReview {
    /// A change is taken out before any suspension. The list stays, so another
    /// preview needs no new read.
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
    async fn step_threads(
        &self,
        command: MobileThreadsCommand,
        reviewed: Option<Arc<MobileThreadsReview>>,
    ) -> MobileThreadsPage {
        let started = Instant::now();
        let Some(review) = reviewed else {
            return match command {
                MobileThreadsCommand::Load { archived } => self
                    .load_threads(started, archived)
                    .await
                    .unwrap_or_else(MobileThreadsPage::missing),
                _ => MobileThreadsPage::missing(Status::RefreshRequired),
            };
        };
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return MobileThreadsPage::missing(Status::RefreshRequired);
        }
        let Some(saved) = review.open() else {
            return MobileThreadsPage::missing(Status::RefreshRequired);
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
            (Err(_), Some(open)) => self.threads_open(started, Status::Unconfirmed, open),
            (Err(status), None) => MobileThreadsPage::missing(status),
            (Ok(Step::Read(question)), _) => self
                .read_threads(started, grant, until, question)
                .await
                .unwrap_or_else(MobileThreadsPage::missing),
            (Ok(Step::Write { attempt, sent }), _) => {
                self.apply_thread(started, grant, until, attempt, sent)
                    .await
            }
        }
    }

    fn threads_request(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantThreadsAction,
    ) -> AssistantThreadsRequest {
        AssistantThreadsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        }
    }

    /// The current grant and the time it allows. A device without the right to
    /// write may still see the list, and the host refuses its changes.
    async fn threads_grant(&self, started: Instant) -> Result<(NonZeroU64, Instant), Status> {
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
        ];
        if !required
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        Ok((
            permissions.grant_revision,
            started + Duration::from_millis(budget),
        ))
    }

    async fn load_threads(
        &self,
        started: Instant,
        archived: bool,
    ) -> Result<MobileThreadsPage, Status> {
        let (grant, until) = self.threads_grant(started).await?;
        let question = Question::Page {
            listing: Listing::new(archived),
            offset: 0,
        };
        self.read_threads(started, grant, until, question).await
    }

    async fn select_thread(&self, thread: Option<String>) -> Result<Status, Status> {
        let thread = thread
            .map(|thread| AssistantThreadId::parse(&thread))
            .transpose()
            .map_err(|_| Status::Denied)?;
        let (grant, until) = self.threads_grant(Instant::now()).await?;
        let request = self.threads_request(grant, AssistantThreadsAction::Select { thread });
        request.validate().map_err(|_| Status::Denied)?;
        let reply = self.exchange_threads(request, (true, Some(until))).await?;
        Ok(selected(&reply.result))
    }

    /// One read or preview. It stores nothing and is never repeated here.
    async fn read_threads(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        question: Question,
    ) -> Result<MobileThreadsPage, Status> {
        let request = self.threads_request(grant, question.action());
        if request.validate().is_err() {
            return if question.names() {
                Ok(MobileThreadsPage {
                    result: Some(MobileThreadsResult::Refused {
                        reason: MobileThreadRefusal::Name,
                    }),
                    ..MobileThreadsPage::missing(Status::Ready)
                })
            } else {
                Err(Status::Denied)
            };
        }
        let reply = self
            .exchange_threads(request, (false, Some(until)))
            .await
            .map_err(|status| refused_read(status, question.first()))?;
        let page = self.threads_page(started, reply, Some(question))?;
        if page.valid_for_millis == 0 {
            return Err(Status::RefreshRequired);
        }
        Ok(page)
    }

    /// Sends one confirmed change once, or asks again for its outcome.
    async fn apply_thread(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        attempt: Attempt,
        sent: bool,
    ) -> MobileThreadsPage {
        let open = |status, sent| {
            self.threads_open(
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
        let request = self.threads_request(grant, attempt.action());
        if request.validate().is_err() {
            return if sent {
                open(Status::Unconfirmed, true)
            } else {
                MobileThreadsPage::missing(Status::Denied)
            };
        }
        let operation = (true, (!sent).then_some(until));
        match self.exchange_threads(request, operation).await {
            Ok(reply) if settles(&reply.result, sent) => self
                .threads_page(started, reply, None)
                .unwrap_or_else(|_| open(Status::Unconfirmed, true)),
            Ok(_) => open(Status::Unconfirmed, true),
            Err(status) => match lost(status, sent) {
                Status::Unconfirmed => open(Status::Unconfirmed, true),
                // The connection failed, so nothing was sent.
                Status::Unavailable => open(Status::Unavailable, false),
                status => MobileThreadsPage::missing(status),
            },
        }
    }

    /// A page whose time is already over is valid for zero milliseconds and
    /// has no review.
    fn threads_page(
        &self,
        started: Instant,
        reply: AssistantThreadsReply,
        asked: Option<Question>,
    ) -> Result<MobileThreadsPage, Status> {
        let AssistantThreadsReply {
            grant_revision,
            revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let expires = match &result {
            AssistantThreadsResult::Review { review_until, .. } => expires_at.min(*review_until),
            _ => expires_at,
        };
        let (result, next) = project(result, revision, writable, asked)?;
        let valid = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid);
        let live = Instant::now() < until && self.reader.current();
        Ok(MobileThreadsPage {
            status: Status::Ready,
            valid_for_millis: if live { valid } else { 0 },
            result: Some(result),
            review: next.filter(|_| live).map(|state| {
                self.threads_review(Authority {
                    grant: grant_revision,
                    until,
                    state,
                })
            }),
        })
    }

    /// Keeps a confirmed change without an answer for its retry.
    fn threads_open(&self, started: Instant, status: Status, open: Authority) -> MobileThreadsPage {
        let sent = matches!(open.state, Bound::Open { sent: true, .. });
        let valid = if sent {
            0
        } else {
            unsent_millis(open.until, started, Instant::now())
        };
        MobileThreadsPage {
            valid_for_millis: valid,
            review: (sent || valid > 0).then(|| self.threads_review(open)),
            ..MobileThreadsPage::missing(status)
        }
    }

    fn threads_review(&self, page: Authority) -> Arc<MobileThreadsReview> {
        Arc::new(MobileThreadsReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(page)),
        })
    }
}

#[cfg(feature = "onion")]
impl From<AssistantThreadRow> for MobileThreadRow {
    fn from(row: AssistantThreadRow) -> Self {
        Self {
            thread: row.thread.map(|thread| thread.as_str().to_owned()),
            name: row.name,
            created_at: row.created_at.map(|time| time.to_string()),
            last_message_at: row.last_message_at.map(|time| time.to_string()),
            archived: row.archived,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantThreadRefusal> for MobileThreadRefusal {
    fn from(reason: AssistantThreadRefusal) -> Self {
        match reason {
            AssistantThreadRefusal::TooMany => Self::TooMany,
            AssistantThreadRefusal::Unknown => Self::Unknown,
            AssistantThreadRefusal::Archived => Self::Archived,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use MobileThreadChange as Change;
    use MobileThreadsCommand as Command;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn main_row() -> AssistantThreadRow {
        AssistantThreadRow {
            thread: None,
            name: None,
            revision: 0,
            created_at: None,
            last_message_at: None,
            archived: false,
        }
    }

    fn row(id: &str, revision: u64) -> Result<AssistantThreadRow, Box<dyn std::error::Error>> {
        Ok(AssistantThreadRow {
            thread: Some(AssistantThreadId::parse(id)?),
            name: Some(format!("Name of {id}")),
            revision,
            created_at: Some(Timestamp::UNIX_EPOCH),
            last_message_at: None,
            archived: false,
        })
    }

    fn view(rows: Vec<AssistantThreadRow>, next_offset: Option<u16>) -> AssistantThreadsResult {
        AssistantThreadsResult::View {
            rows,
            next_offset,
            active: None,
        }
    }

    fn listing(writable: bool) -> Result<Bound, Box<dyn std::error::Error>> {
        let asked = Question::Page {
            listing: Listing::new(false),
            offset: 0,
        };
        let page = view(vec![main_row(), row("first", 4)?], Some(2));
        let (_, next) = project(page, 9, writable, Some(asked)).map_err(|_| "page")?;
        Ok(next.ok_or("no next step")?)
    }

    fn attempt() -> Attempt {
        Attempt {
            change: AssistantThreadChange::Create {
                name: "Travel".into(),
            },
            review: "cd".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
            request_id: "request-1".into(),
        }
    }

    fn refreshes(state: Bound, command: Command) -> bool {
        matches!(state.step(command), Err(Status::RefreshRequired))
    }

    #[test]
    fn a_position_names_the_row_across_two_pages() -> TestResult {
        let Ok(Step::Read(question)) = listing(true)?.step(Command::More) else {
            return Err("no second page".into());
        };
        assert!(!question.first());
        assert!(matches!(
            question.action(),
            AssistantThreadsAction::List {
                archived: false,
                offset: 2,
                expected: Some(9),
            }
        ));
        let (shown, next) = project(view(vec![row("second", 7)?], None), 9, true, Some(question))
            .map_err(|_| "second page")?;
        let MobileThreadsResult::View {
            rows, more: false, ..
        } = shown
        else {
            return Err("no list".into());
        };
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].thread.as_deref(), Some("second"));
        let list = next.ok_or("no next step")?;
        for (index, id, revision) in [(1, "first", 4), (2, "second", 7)] {
            let step = list.clone().step(Command::Preview {
                change: Change::SetArchived {
                    index,
                    archived: true,
                },
            });
            let Ok(Step::Read(Question::Preview(AssistantThreadChange::SetArchived {
                thread,
                expected,
                archived: true,
            }))) = step
            else {
                return Err("no preview".into());
            };
            assert_eq!((thread.as_str(), expected), (id, revision));
        }
        assert!(refreshes(list, Command::More));
        Ok(())
    }

    #[test]
    fn a_repeated_row_ends_the_list() -> TestResult {
        let Ok(Step::Read(question)) = listing(true)?.step(Command::More) else {
            return Err("no second page".into());
        };
        assert!(matches!(
            project(view(vec![row("first", 4)?], None), 9, true, Some(question)),
            Err(Status::RefreshRequired)
        ));
        Ok(())
    }

    #[test]
    fn the_main_conversation_cannot_be_renamed_or_archived() -> TestResult {
        for index in [0, 2, u32::MAX] {
            for change in [
                Change::Rename {
                    index,
                    name: "Travel".into(),
                },
                Change::SetArchived {
                    index,
                    archived: true,
                },
            ] {
                assert!(refreshes(listing(true)?, Command::Preview { change }));
            }
        }
        Ok(())
    }

    #[test]
    fn a_reader_gets_more_rows_but_no_change() -> TestResult {
        let change = Change::Create {
            name: "Travel".into(),
        };
        assert!(matches!(
            listing(false)?.step(Command::Preview { change }),
            Err(Status::Denied)
        ));
        assert!(listing(false)?.step(Command::More).is_ok());
        let asked = Question::Page {
            listing: Listing::new(false),
            offset: 0,
        };
        let (_, next) =
            project(view(vec![main_row()], None), 0, false, Some(asked)).map_err(|_| "page")?;
        assert!(next.is_none());
        Ok(())
    }

    #[test]
    fn each_page_permits_only_its_own_steps() -> TestResult {
        for command in [
            Command::Load { archived: false },
            Command::Confirm,
            Command::Retry,
        ] {
            assert!(refreshes(listing(true)?, command));
        }
        assert!(refreshes(Bound::Reviewed(attempt()), Command::Retry));
        let open = Bound::Open {
            attempt: attempt(),
            sent: true,
        };
        assert!(refreshes(open, Command::Confirm));
        Ok(())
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
            AssistantThreadsAction::Apply { request_id, .. } if request_id == "request-1"
        ));
        Ok(())
    }

    #[test]
    fn a_change_is_taken_once_and_the_list_stays() -> TestResult {
        let review = |state| MobileThreadsReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                until: Instant::now(),
                state,
            })),
        };
        let page = review(listing(true)?);
        assert!(page.open().is_some() && page.open().is_some());
        let single = review(Bound::Reviewed(attempt()));
        assert!(single.open().is_some() && single.open().is_none());
        Ok(())
    }

    #[test]
    fn a_possibly_sent_change_stays_open_whatever_a_retry_reports() {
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
        let protected = AssistantThreadsResult::Protected {};
        assert!(settles(&protected, false) && !settles(&protected, true));
        assert!(settles(&AssistantThreadsResult::Conflict {}, true));
    }

    #[test]
    fn only_a_name_is_refused_on_this_device() -> TestResult {
        let thread = AssistantThreadId::parse("first")?;
        assert!(
            Question::Preview(AssistantThreadChange::Create {
                name: String::new()
            })
            .names()
        );
        assert!(
            Question::Preview(AssistantThreadChange::Rename {
                thread: thread.clone(),
                expected: 1,
                name: String::new(),
            })
            .names()
        );
        assert!(
            !Question::Preview(AssistantThreadChange::SetArchived {
                thread,
                expected: 1,
                archived: true,
            })
            .names()
        );
        Ok(())
    }

    #[test]
    fn every_answer_keeps_its_meaning() -> TestResult {
        for (host, shown) in [
            (
                AssistantThreadRefusal::TooMany,
                MobileThreadRefusal::TooMany,
            ),
            (
                AssistantThreadRefusal::Unknown,
                MobileThreadRefusal::Unknown,
            ),
            (
                AssistantThreadRefusal::Archived,
                MobileThreadRefusal::Archived,
            ),
        ] {
            assert_eq!(MobileThreadRefusal::from(host), shown);
            let refused = AssistantThreadsResult::Refused { reason: host };
            assert_eq!(selected(&refused), Status::RefreshRequired);
            assert!(matches!(
                project(refused, 0, true, None),
                Ok((MobileThreadsResult::Refused { reason }, None)) if reason == shown
            ));
        }
        assert!(matches!(
            project(AssistantThreadsResult::Conflict {}, 0, true, None),
            Ok((MobileThreadsResult::Changed, None))
        ));
        assert!(matches!(
            project(AssistantThreadsResult::Protected {}, 0, true, None),
            Ok((MobileThreadsResult::Protected, None))
        ));
        let applied = AssistantThreadsResult::Applied {
            row: row("first", 1)?,
            replayed: true,
        };
        let Ok((
            MobileThreadsResult::Applied {
                row: shown,
                replayed: true,
            },
            None,
        )) = project(applied, 1, true, None)
        else {
            return Err("no applied change".into());
        };
        assert_eq!(shown.name.as_deref(), Some("Name of first"));
        assert_eq!(shown.created_at, Some(Timestamp::UNIX_EPOCH.to_string()));
        // An unknown time never becomes a known one.
        assert_eq!(shown.last_message_at, None);
        let main = MobileThreadRow::from(main_row());
        assert!(main.thread.is_none() && main.name.is_none() && main.created_at.is_none());
        assert_eq!(
            selected(&AssistantThreadsResult::Selected { thread: None }),
            Status::Applied
        );
        assert_eq!(
            selected(&AssistantThreadsResult::Protected {}),
            Status::Denied
        );
        assert_eq!(
            selected(&AssistantThreadsResult::Conflict {}),
            Status::Unavailable
        );
        Ok(())
    }

    #[test]
    fn only_a_complete_thread_id_selects_a_conversation() {
        assert!(thread_id("thread-1").is_some());
        for invalid in ["", " ", "a b", "../x"] {
            assert!(thread_id(invalid).is_none());
        }
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn named_conversations_need_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit
        .conversation_threads(MobileThreadsCommand::Load { archived: false }, None)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.review.is_none());
    assert_eq!(visit.remember_thread(None).await, Status::Unsupported);
    assert!(
        visit
            .thread_conversation("thread-1".into(), false)
            .await
            .is_err()
    );
    assert!(visit.conversation_owner().is_none());
}
