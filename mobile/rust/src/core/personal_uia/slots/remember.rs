//! Keeping one message as a memory. The owner opens one complete visible
//! message or a waiting text, edits the draft and confirms it. The app names a
//! message by the selector of the visible page and a waiting text or a saved
//! fact by its position. It never supplies an item, a digest or a revision. A
//! change is sent once, and after a lost answer only the identical request may
//! follow. The answer of the assistant is never read here: only the list of
//! the host says what was saved.

use super::super::{
    MobileMemoryLearning, MobilePersonalUiaMessageRole, MobilePersonalUiaSettingsStatus as Status,
};
use super::{MobilePersonalUiaVisit, MobileSensitivity};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{
        PersonalUiaLane, PersonalUiaReader, history::VisibleNotes, settings::ReviewedOperation,
        valid_interval,
    },
    harw_protocol::uia::{
        ASSISTANT_MEMORY_CANDIDATES, AssistantCapability, AssistantFactSuggestion,
        AssistantHistoryPage, AssistantHistoryRole, AssistantMemoryAction,
        AssistantMemoryCandidateAction, AssistantMemoryCandidateDraft,
        AssistantMemoryCandidateOrigin, AssistantMemoryCandidateReason,
        AssistantMemoryCandidateReceipt, AssistantMemoryCandidateResult,
        AssistantMemoryCandidateRow, AssistantMemoryCandidateSource, AssistantMemoryCandidateState,
        AssistantMemoryCandidateTarget, AssistantMemoryLearning, AssistantMemoryReply,
        AssistantMemoryRequest, AssistantMemoryResult, AssistantPermissionsRequest,
        AssistantPresentationSnapshot, AssistantSensitivity, UiaProtocolError, assistant_fact_name,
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
/// Time to edit a draft. The host checks target and revision again.
#[cfg(feature = "onion")]
const WRITING_MILLIS: u64 = 900_000;
/// Only at the start of a message, and only before white space.
#[cfg(feature = "onion")]
const DIRECTIVE: &str = "/remember";

/// Only a candidate. The first read returns the rights of this device, and an
/// older host is noticed only then.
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

/// The text of one possible fact.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRememberDraft {
    /// Name of the fact, from `a-z`, `0-9` and `-`.
    pub fact: String,
    pub text: String,
    pub sensitivity: MobileSensitivity,
    /// The fact ends at this instant. None follows the rules of its space.
    #[uniffi(default = None)]
    pub valid_until: Option<String>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRememberCommand {
    /// Only whether this device may save here.
    Load,
    /// The waiting texts and the newest saved facts.
    Show,
    /// The next waiting texts behind those already shown.
    More,
    /// `message` is the note selector of a message on the visible page.
    Open {
        message: String,
    },
    /// Like `Open`, but beside the foreground reads.
    Follow {
        message: String,
    },
    /// Saves exactly this draft. `waiting` is a position on the page before.
    /// None is the opened message.
    Save {
        waiting: Option<u32>,
        draft: MobileRememberDraft,
    },
    /// Lets the draft wait, or replaces the text that waits.
    Later {
        waiting: Option<u32>,
        draft: MobileRememberDraft,
    },
    Discard {
        waiting: u32,
    },
    /// `saved` is a position on the page before.
    Undo {
        saved: u32,
    },
    /// Sends exactly the request again whose outcome is unknown.
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRememberTargetState {
    Ready,
    Offline,
    /// The write right for the space is missing.
    NoRight,
}

/// The one space that this conversation writes to.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileRememberTarget {
    pub space: String,
    /// Single records of the space can be released to devices.
    pub shared: bool,
    pub learning: MobileMemoryLearning,
    pub state: MobileRememberTargetState,
}

/// Why a text waits instead of being saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRememberReason {
    Review,
    NoTarget,
    Offline,
    NoRight,
    Quoted,
    /// Can only be saved after its text was edited.
    Instruction,
    Sensitive,
    LookBack,
    NoRoom,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRememberRow {
    /// Opaque. Only finds the row again after a reload. Never display it.
    pub key: String,
    /// None is a finding of the assistant's own look back.
    pub role: Option<MobilePersonalUiaMessageRole>,
    /// The space when the text was kept. Only the current target counts.
    pub space: Option<String>,
    pub draft: MobileRememberDraft,
    pub reason: MobileRememberReason,
    pub created: String,
    /// The host drops the text then.
    pub expires_at: String,
}

/// One fact that this device saved from here, without its text.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRememberReceipt {
    /// Opaque. Never display it.
    pub key: String,
    pub space: String,
    pub fact: String,
    /// Saved for an explicit `/remember` without another question.
    pub automatic: bool,
    pub at: String,
    /// Whether the host still offers to undo it.
    pub undo: bool,
}

/// What is known about the opened message.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRememberSubject {
    pub role: Option<MobilePersonalUiaMessageRole>,
    /// None if the message cannot be used whole. It is never cut.
    pub draft: Option<MobileRememberDraft>,
    /// Position of the text that already waits for this message.
    pub waiting: Option<u32>,
    /// Position of the fact that was already saved from this message.
    pub saved: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRememberView {
    /// None if there is no space to write to, or none this device may see.
    pub target: Option<MobileRememberTarget>,
    /// False if the owner excluded this conversation from memory.
    pub remembers: bool,
    /// Every waiting text loaded so far, newest first.
    pub rows: Vec<MobileRememberRow>,
    pub more: bool,
    pub saved: Vec<MobileRememberReceipt>,
    pub subject: Option<MobileRememberSubject>,
}

/// `replay` means that an earlier identical request had already done it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRememberOutcome {
    Saved {
        replay: bool,
    },
    Waiting {
        replay: bool,
    },
    Discarded {
        replay: bool,
    },
    Undone {
        replay: bool,
    },
    /// Another fact has this name. Nothing was changed.
    NameTaken,
    /// The target or the entry is no longer as shown. Nothing was changed.
    Conflict,
    /// Name, text or end date cannot be used. Nothing was sent.
    Invalid,
}

/// Single-use permission for the next step on one page. After an unknown
/// outcome it only admits `Repeat`.
#[derive(uniffi::Object)]
pub struct MobileRememberReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileRememberPage {
    pub status: Status,
    pub valid_for_millis: u64,
    /// Whether this device may save here. None without an answer, which is no
    /// refusal.
    pub offered: Option<bool>,
    pub view: Option<MobileRememberView>,
    /// What became of a change. It stays true if the list after it is missing.
    pub outcome: Option<MobileRememberOutcome>,
    pub review: Option<Arc<MobileRememberReview>>,
}

impl MobileRememberPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            offered: None,
            view: None,
            outcome: None,
            review: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Load`, `Show`, `Open` and `Follow` need no review. Any other command
    /// consumes the review of the page before, even if it fails. A command
    /// that was refused before sending returns a new one.
    pub async fn remember_facts(
        &self,
        command: MobileRememberCommand,
        reviewed: Option<Arc<MobileRememberReview>>,
    ) -> MobileRememberPage {
        #[cfg(feature = "onion")]
        {
            self.decide_remember(command, reviewed)
                .await
                .unwrap_or_else(MobileRememberPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, reviewed);
            MobileRememberPage::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
struct Authority {
    terms: Terms,
    state: Bound,
}

/// What every step after one list shares.
#[cfg(feature = "onion")]
struct Terms {
    grant: NonZeroU64,
    capabilities: Vec<AssistantCapability>,
    sharing: NonZeroU64,
    until: Instant,
    /// End of the display. A draft can still be confirmed after it.
    shown_until: Instant,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
enum Bound {
    Listed(Box<Listed>),
    /// Exactly this request may already have taken effect.
    Uncertain {
        request: Box<AssistantMemoryRequest>,
        subject: Option<Chosen>,
    },
}

#[cfg(feature = "onion")]
struct Listed {
    target: Option<AssistantMemoryCandidateTarget>,
    remembers: bool,
    rows: Vec<AssistantMemoryCandidateRow>,
    saved: Vec<AssistantMemoryCandidateReceipt>,
    next_offset: Option<u16>,
    subject: Option<Chosen>,
}

/// The opened message with its proposed draft. None if it cannot be used.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Chosen {
    item: ItemId,
    role: AssistantHistoryRole,
    draft: Option<AssistantMemoryCandidateDraft>,
}

/// The current grant and the time until this device must ask again.
#[cfg(feature = "onion")]
struct Granted {
    revision: NonZeroU64,
    capabilities: Vec<AssistantCapability>,
    budget: u64,
}

/// A permitted change. That of a message is built from the visible page.
#[cfg(feature = "onion")]
enum Decision {
    Message {
        save: bool,
        draft: AssistantMemoryCandidateDraft,
    },
    Entry(AssistantMemoryCandidateAction),
}

/// Why nothing is sent. The same page stays usable.
#[cfg(feature = "onion")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// The command names nothing on this page.
    Stale,
    /// Learning, the conversation or the target does not admit it.
    Missing,
    /// The draft itself cannot be used.
    Invalid,
}

#[cfg(feature = "onion")]
impl Listed {
    fn new(result: AssistantMemoryCandidateResult, subject: Option<Chosen>) -> Self {
        let mut listed = Self {
            target: None,
            remembers: false,
            rows: Vec::new(),
            saved: Vec::new(),
            next_offset: None,
            subject,
        };
        listed.append(result);
        listed
    }

    /// The newest answer replaces everything but the rows shown before.
    fn append(&mut self, result: AssistantMemoryCandidateResult) {
        self.target = result.target;
        self.remembers = result.remembers;
        self.saved = result.saved;
        self.next_offset = result.next_offset;
        if !self.remembers {
            self.rows.clear();
        }
        for row in result.rows {
            if self.rows.len() < ASSISTANT_MEMORY_CANDIDATES
                && self.rows.iter().all(|shown| shown.id != row.id)
            {
                self.rows.push(row);
            }
        }
        if self.rows.len() >= ASSISTANT_MEMORY_CANDIDATES {
            self.next_offset = None;
        }
    }

    /// Position of what waits for the opened message and of what was saved.
    fn found(&self, item: &ItemId) -> (Option<usize>, Option<usize>) {
        let waiting = self.rows.iter().position(|row| match &row.origin {
            AssistantMemoryCandidateOrigin::Message { item: from, .. } => from == item,
            AssistantMemoryCandidateOrigin::LookBack => false,
        });
        let id = waiting
            .and_then(|index| self.rows.get(index))
            .map(|row| row.id);
        let saved = self
            .saved
            .iter()
            .position(|receipt| receipt.item.as_ref() == Some(item) || Some(receipt.id) == id);
        (waiting, saved)
    }

    /// Neither an excluded conversation nor a space that learns nothing takes
    /// a text. The host refuses both without a distinct answer.
    fn admits(&self) -> Result<(), Refused> {
        let off = self
            .target
            .as_ref()
            .is_some_and(|target| target.learning == AssistantMemoryLearning::Off);
        if self.remembers && !off {
            Ok(())
        } else {
            Err(Refused::Missing)
        }
    }

    fn ready(&self) -> Result<&AssistantMemoryCandidateTarget, Refused> {
        self.admits()?;
        self.target
            .as_ref()
            .filter(|target| target.state == AssistantMemoryCandidateState::Ready)
            .ok_or(Refused::Missing)
    }

    /// The waiting text, or None for the opened message.
    fn chosen(
        &self,
        waiting: Option<u32>,
    ) -> Result<Option<&AssistantMemoryCandidateRow>, Refused> {
        match waiting {
            Some(index) => at(&self.rows, index).map(Some),
            None => match &self.subject {
                Some(chosen) if chosen.draft.is_some() => Ok(None),
                Some(_) => Err(Refused::Missing),
                None => Err(Refused::Stale),
            },
        }
    }
}

#[cfg(feature = "onion")]
fn at<T>(rows: &[T], index: u32) -> Result<&T, Refused> {
    usize::try_from(index)
        .ok()
        .and_then(|index| rows.get(index))
        .ok_or(Refused::Stale)
}

/// Every check that needs no host. Nothing is sent before it passes.
#[cfg(feature = "onion")]
fn decision(
    listed: &Listed,
    command: MobileRememberCommand,
    now: Timestamp,
) -> Result<Decision, Refused> {
    use AssistantMemoryCandidateAction as Action;
    use AssistantMemoryCandidateSource as Source;
    use MobileRememberCommand as Command;
    match command {
        Command::Save { waiting, draft } => {
            let row = listed.chosen(waiting)?;
            let target = listed.ready()?;
            let draft = native_draft(draft, now).ok_or(Refused::Invalid)?;
            let Some(row) = row else {
                return Ok(Decision::Message { save: true, draft });
            };
            if row.reason == AssistantMemoryCandidateReason::Instruction
                && row.draft.text == draft.text
            {
                return Err(Refused::Invalid);
            }
            Ok(Decision::Entry(Action::Remember {
                source: Source::Candidate { id: row.id },
                space: target.space.clone(),
                selection: target.selection,
                expected: 0,
                draft,
            }))
        }
        Command::Later { waiting, draft } => {
            let row = listed.chosen(waiting)?;
            listed.admits()?;
            let draft = native_draft(draft, now).ok_or(Refused::Invalid)?;
            Ok(match row {
                Some(row) => Decision::Entry(Action::Keep {
                    source: Source::Candidate { id: row.id },
                    expected: row.revision,
                    draft,
                }),
                None => Decision::Message { save: false, draft },
            })
        }
        Command::Discard { waiting } => {
            let row = at(&listed.rows, waiting)?;
            Ok(Decision::Entry(Action::Dismiss {
                id: row.id,
                expected: row.revision,
            }))
        }
        Command::Undo { saved } => {
            let receipt = at(&listed.saved, saved)?;
            if !receipt.undo {
                return Err(Refused::Missing);
            }
            Ok(Decision::Entry(Action::Undo {
                id: receipt.id,
                expected: receipt.revision,
            }))
        }
        Command::Load
        | Command::Show
        | Command::More
        | Command::Open { .. }
        | Command::Follow { .. }
        | Command::Repeat => Err(Refused::Stale),
    }
}

/// The stored request, unchanged. Nothing else may follow an unknown outcome.
#[cfg(feature = "onion")]
fn repeated(state: &Bound, command: &MobileRememberCommand) -> Option<AssistantMemoryRequest> {
    match (state, command) {
        (Bound::Uncertain { request, .. }, MobileRememberCommand::Repeat) => {
            Some(request.as_ref().clone())
        }
        _ => None,
    }
}

/// The message is selected again from the visible page, so that a text that is
/// no longer shown is never confirmed.
#[cfg(feature = "onion")]
fn from_message(
    current: &AssistantPresentationSnapshot,
    page: &AssistantHistoryPage,
    item: &ItemId,
    target: Option<&AssistantMemoryCandidateTarget>,
    draft: AssistantMemoryCandidateDraft,
) -> Result<AssistantMemoryAction, UiaProtocolError> {
    let fact = AssistantFactSuggestion::from_visible(current, page, item.as_str())?;
    match target {
        Some(target) => fact.into_remember(current, page, target, draft),
        None => fact.into_keep(current, page, draft),
    }
}

/// The text behind an explicit command, like the host reads it.
#[cfg(feature = "onion")]
fn directive(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(DIRECTIVE)?;
    (rest.starts_with(char::is_whitespace) && !rest.trim().is_empty()).then(|| rest.trim())
}

/// Role and proposed draft of one message of the visible page.
#[cfg(feature = "onion")]
fn chosen(
    current: &AssistantPresentationSnapshot,
    page: &AssistantHistoryPage,
    item: &ItemId,
) -> Result<Chosen, Status> {
    let row = page
        .messages
        .iter()
        .find(|row| row.id == *item)
        .ok_or(Status::RefreshRequired)?;
    let draft = match AssistantFactSuggestion::from_visible(current, page, item.as_str()) {
        Ok(fact) => {
            let (name, text) = match directive(fact.text()) {
                Some(rest) if fact.role() == AssistantHistoryRole::User => {
                    (assistant_fact_name(rest), rest.to_owned())
                }
                _ => (fact.name().to_owned(), fact.text().to_owned()),
            };
            Some(AssistantMemoryCandidateDraft {
                fact: name,
                text,
                sensitivity: AssistantSensitivity::Unspecified,
                valid_until: None,
            })
        }
        Err(UiaProtocolError::Capabilities) => return Err(Status::Denied),
        // Too long, incomplete or not safe to show. It is never cut.
        Err(_) => None,
    };
    Ok(Chosen {
        item: item.clone(),
        role: row.role,
        draft,
    })
}

/// What the answer of the host proves about one change.
#[cfg(feature = "onion")]
fn outcome(
    action: &AssistantMemoryAction,
    result: &AssistantMemoryResult,
) -> Option<MobileRememberOutcome> {
    use AssistantMemoryCandidateAction as Action;
    use MobileRememberOutcome as Outcome;
    let AssistantMemoryAction::Candidates { action } = action else {
        return None;
    };
    match (result, action) {
        (_, Action::List { .. }) => None,
        (AssistantMemoryResult::Changed { replay, .. }, action) => {
            let replay = *replay;
            Some(match action {
                Action::Remember { .. } => Outcome::Saved { replay },
                Action::Keep { .. } => Outcome::Waiting { replay },
                Action::Dismiss { .. } => Outcome::Discarded { replay },
                Action::Undo { .. } => Outcome::Undone { replay },
                Action::List { .. } => return None,
            })
        }
        (
            AssistantMemoryResult::Conflict {
                current_revision: Some(_),
            },
            Action::Remember { .. },
        ) => Some(Outcome::NameTaken),
        (AssistantMemoryResult::Conflict { .. }, _) => Some(Outcome::Conflict),
        _ => None,
    }
}

/// The host can still refuse after it stored the change, so then the outcome
/// is open. The permission read already ended the view of a withdrawn grant,
/// so a refused read never does.
#[cfg(feature = "onion")]
fn refused(status: Status, writing: bool) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy if writing => Status::Unconfirmed,
        Status::Revoked => Status::Unavailable,
        status => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn decide_remember(
        &self,
        command: MobileRememberCommand,
        reviewed: Option<Arc<MobileRememberReview>>,
    ) -> Result<MobileRememberPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        match command {
            MobileRememberCommand::Load => self.check_remember().await,
            MobileRememberCommand::Show => {
                self.look_at_remember(None, None, PersonalUiaLane::Activity)
                    .await
            }
            MobileRememberCommand::Open { message } => {
                let message = self.remember_message(&message)?;
                self.look_at_remember(Some(message), None, PersonalUiaLane::Activity)
                    .await
            }
            MobileRememberCommand::Follow { message } => {
                let message = self.remember_message(&message)?;
                self.look_at_remember(Some(message), None, PersonalUiaLane::Alert)
                    .await
            }
            command => {
                let saved = self.remember_authority(reviewed)?;
                self.continue_remember(saved, command).await
            }
        }
    }

    /// Everything that follows a page. The permission is already taken.
    async fn continue_remember(
        &self,
        saved: Authority,
        command: MobileRememberCommand,
    ) -> Result<MobileRememberPage, Status> {
        let request = repeated(&saved.state, &command);
        let Authority { terms, state } = saved;
        let listed = match (state, request) {
            (Bound::Uncertain { subject, .. }, Some(request)) => {
                return self.repeat_remember(terms, request, subject).await;
            }
            // Only the identical request may follow an unknown outcome.
            (state @ Bound::Uncertain { .. }, None) => {
                return Ok(self.remember_page(
                    Status::RefreshRequired,
                    None,
                    Authority { terms, state },
                ));
            }
            (Bound::Listed(listed), _) => listed,
        };
        if command == MobileRememberCommand::More {
            return self.more_remember(terms, listed).await;
        }
        let change = match decision(&listed, command, Timestamp::now()) {
            Ok(Decision::Message { save, draft }) => {
                match self.remember_visible_action(&terms, &listed, save, draft) {
                    Ok(built) => built,
                    Err(status) => {
                        return Ok(self.listed_remember(status, None, terms, listed));
                    }
                }
            }
            Ok(Decision::Entry(action)) => (
                AssistantMemoryAction::Candidates { action },
                ReviewedOperation::from((true, Some(terms.until))),
            ),
            Err(reason) => {
                let (status, outcome) = match reason {
                    Refused::Stale => (Status::RefreshRequired, None),
                    Refused::Missing => (Status::Unavailable, None),
                    Refused::Invalid => (Status::Ready, Some(MobileRememberOutcome::Invalid)),
                };
                return Ok(self.listed_remember(status, outcome, terms, listed));
            }
        };
        let (action, operation) = change;
        let request = self.remember_request(terms.grant, Some(terms.sharing), action);
        match self
            .send_remember(request.clone(), operation, PersonalUiaLane::Activity)
            .await
        {
            Ok((reply, _)) => {
                self.settle_remember(terms, request, listed.subject, reply)
                    .await
            }
            Err(Status::Unconfirmed) => Ok(self.uncertain_remember(terms, request, listed.subject)),
            // Nothing was sent, so the same page stays usable.
            Err(status) => Ok(self.listed_remember(status, None, terms, listed)),
        }
    }

    /// No failure of a repeat can settle what became of the first request.
    async fn repeat_remember(
        &self,
        terms: Terms,
        request: AssistantMemoryRequest,
        subject: Option<Chosen>,
    ) -> Result<MobileRememberPage, Status> {
        let operation = ReviewedOperation::from((true, Some(terms.until)));
        match self
            .send_remember(request.clone(), operation, PersonalUiaLane::Activity)
            .await
        {
            Ok((reply, _)) => self.settle_remember(terms, request, subject, reply).await,
            Err(_) => Ok(self.uncertain_remember(terms, request, subject)),
        }
    }

    /// The answer is definite even if its lifetime is over. The list after it
    /// is read once, and its failure changes nothing about the outcome.
    async fn settle_remember(
        &self,
        terms: Terms,
        request: AssistantMemoryRequest,
        subject: Option<Chosen>,
        reply: AssistantMemoryReply,
    ) -> Result<MobileRememberPage, Status> {
        let Some(outcome) = outcome(&request.action, &reply.result) else {
            return Ok(self.uncertain_remember(terms, request, subject));
        };
        let fresh = self
            .look_at_remember(None, subject, PersonalUiaLane::Activity)
            .await
            .unwrap_or_else(MobileRememberPage::missing);
        Ok(MobileRememberPage {
            status: Status::Ready,
            outcome: Some(outcome),
            ..fresh
        })
    }

    /// Whether this device may save here. It takes no lane of a foreground
    /// read and shows nothing.
    async fn check_remember(&self) -> Result<MobileRememberPage, Status> {
        let started = Instant::now();
        let lane = PersonalUiaLane::Alert;
        let granted = self.remember_grant(lane).await?;
        let until = Some(started + Duration::from_millis(granted.budget.min(LEASE_MILLIS)));
        let request =
            self.remember_request(granted.revision, None, AssistantMemoryAction::Overview);
        let (reply, negotiated) = self
            .send_remember(request, (false, until).into(), lane)
            .await?;
        Ok(MobileRememberPage {
            offered: Some(negotiated && reply.access.save),
            ..MobileRememberPage::missing(Status::Ready)
        })
    }

    /// The first page of the list, for one message or for `kept`, the message
    /// of the page before.
    async fn look_at_remember(
        &self,
        message: Option<(ItemId, Weak<VisibleNotes>)>,
        kept: Option<Chosen>,
        lane: PersonalUiaLane,
    ) -> Result<MobileRememberPage, Status> {
        let started = Instant::now();
        let granted = self.remember_grant(lane).await?;
        let until = Some(started + Duration::from_millis(granted.budget.min(LEASE_MILLIS)));
        // Leaving the visible page before the read ends the read of a message.
        let (subject, operation) = match message {
            Some((item, visible)) => {
                let subject = {
                    let page = self.remember_visible()?;
                    let current = self.remember_presentation(&granted.capabilities);
                    chosen(&current, &page.page, &item)?
                };
                let operation = ReviewedOperation::note(false, until, visible);
                (Some(subject), operation)
            }
            None => (kept, ReviewedOperation::from((false, until))),
        };
        let request = self.remember_request(granted.revision, None, list_from(0));
        let (reply, negotiated) = self.send_remember(request, operation, lane).await?;
        if !negotiated || !reply.access.save {
            return Ok(MobileRememberPage {
                offered: Some(false),
                ..MobileRememberPage::missing(Status::Ready)
            });
        }
        let AssistantMemoryResult::Candidates { result } = reply.result else {
            return Err(Status::Unavailable);
        };
        let lease = valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS);
        let shown_until = started + Duration::from_millis(lease);
        if Instant::now() >= shown_until || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let terms = Terms {
            grant: granted.revision,
            capabilities: granted.capabilities,
            sharing: reply.sharing_revision,
            until: started + Duration::from_millis(granted.budget.min(WRITING_MILLIS)),
            shown_until,
        };
        let listed = Box::new(Listed::new(*result, subject));
        Ok(self.listed_remember(Status::Ready, None, terms, listed))
    }

    async fn more_remember(
        &self,
        mut terms: Terms,
        mut listed: Box<Listed>,
    ) -> Result<MobileRememberPage, Status> {
        let Some(offset) = listed.next_offset else {
            return Ok(self.listed_remember(Status::Ready, None, terms, listed));
        };
        let started = Instant::now();
        let request = self.remember_request(terms.grant, Some(terms.sharing), list_from(offset));
        let reply = match self
            .send_remember(
                request,
                (false, Some(terms.until)).into(),
                PersonalUiaLane::Activity,
            )
            .await
        {
            Ok((reply, _)) => reply,
            // Nothing was changed, so the same page may be asked for again.
            Err(Status::Busy) => {
                return Ok(self.listed_remember(Status::Busy, None, terms, listed));
            }
            Err(status) => return Err(status),
        };
        let AssistantMemoryResult::Candidates { result } = reply.result else {
            return Err(Status::Unavailable);
        };
        let lease = valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS);
        // The rows before keep their own end.
        terms.shown_until = terms
            .shown_until
            .min(started + Duration::from_millis(lease));
        listed.append(*result);
        Ok(self.listed_remember(Status::Ready, None, terms, listed))
    }

    /// Only a weak reference to the visible page may outlive this call, or
    /// leaving the page would go unnoticed.
    fn remember_message(&self, selector: &str) -> Result<(ItemId, Weak<VisibleNotes>), Status> {
        let page = self.remember_visible()?;
        let id = page.item(selector).ok_or(Status::RefreshRequired)?;
        let item = page
            .page
            .messages
            .iter()
            .find(|row| row.id.as_str() == id)
            .map(|row| row.id.clone())
            .ok_or(Status::RefreshRequired)?;
        Ok((item, Arc::downgrade(&page)))
    }

    /// The visible page of the main conversation, never of a named one.
    fn remember_visible(&self) -> Result<Arc<VisibleNotes>, Status> {
        self.visible_notes
            .lock()
            .ok()
            .and_then(|page| page.clone())
            .filter(|page| page.thread.is_none())
            .ok_or(Status::RefreshRequired)
    }

    /// Discovery withholds optional capabilities. The permissions read verified
    /// this exact instance and definition.
    fn remember_presentation(
        &self,
        capabilities: &[AssistantCapability],
    ) -> AssistantPresentationSnapshot {
        let mut current = self.verified_presentation.clone();
        current.capabilities = capabilities.to_vec();
        current
    }

    /// A plain refresh of the page keeps the draft. Only a page that no longer
    /// shows the message ends it.
    fn remember_visible_action(
        &self,
        terms: &Terms,
        listed: &Listed,
        save: bool,
        draft: AssistantMemoryCandidateDraft,
    ) -> Result<(AssistantMemoryAction, ReviewedOperation), Status> {
        let subject = listed.subject.as_ref().ok_or(Status::RefreshRequired)?;
        let page = self.remember_visible()?;
        let current = self.remember_presentation(&terms.capabilities);
        let target = listed.target.as_ref().filter(|_| save);
        let action = from_message(&current, &page.page, &subject.item, target, draft)
            .map_err(|_| Status::RefreshRequired)?;
        let visible = Arc::downgrade(&page);
        Ok((
            action,
            ReviewedOperation::note(true, Some(terms.until), visible),
        ))
    }

    async fn remember_grant(&self, lane: PersonalUiaLane) -> Result<Granted, Status> {
        let permissions = self
            .reader
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
                lane,
            )
            .await?;
        Ok(Granted {
            revision: permissions.grant_revision,
            budget: valid_interval(permissions.checked_at, permissions.expires_at),
            capabilities: permissions.capabilities,
        })
    }

    fn remember_request(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantMemoryAction,
    ) -> AssistantMemoryRequest {
        AssistantMemoryRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        }
    }

    /// One request and whether its connection negotiated the spaces.
    async fn send_remember(
        &self,
        request: AssistantMemoryRequest,
        operation: ReviewedOperation,
        lane: PersonalUiaLane,
    ) -> Result<(AssistantMemoryReply, bool), Status> {
        let writing = request.action.writes();
        // Refused here, so nothing was sent.
        request.validate().map_err(|_| Status::Unavailable)?;
        self.reader
            .exchange_memory(request, operation, lane)
            .await
            .map(|(reply, known)| (reply, known.spaces))
            .map_err(|status| refused(status, writing))
    }

    /// Single use. Taken before any suspension.
    fn remember_authority(
        &self,
        reviewed: Option<Arc<MobileRememberReview>>,
    ) -> Result<Authority, Status> {
        reviewed
            .filter(|review| review.reader.ptr_eq(&Arc::downgrade(&self.reader)))
            .and_then(|review| review.page.lock().ok().and_then(|mut slot| slot.take()))
            .filter(|saved| Instant::now() < saved.terms.until)
            .ok_or(Status::RefreshRequired)
    }

    fn listed_remember(
        &self,
        status: Status,
        outcome: Option<MobileRememberOutcome>,
        terms: Terms,
        listed: Box<Listed>,
    ) -> MobileRememberPage {
        let state = Bound::Listed(listed);
        self.remember_page(status, outcome, Authority { terms, state })
    }

    fn uncertain_remember(
        &self,
        terms: Terms,
        request: AssistantMemoryRequest,
        subject: Option<Chosen>,
    ) -> MobileRememberPage {
        let state = Bound::Uncertain {
            request: Box::new(request),
            subject,
        };
        self.remember_page(Status::Unconfirmed, None, Authority { terms, state })
    }

    /// The page of one state with its next permission. Without time left there
    /// is only the status.
    fn remember_page(
        &self,
        status: Status,
        outcome: Option<MobileRememberOutcome>,
        authority: Authority,
    ) -> MobileRememberPage {
        let now = Instant::now();
        let mut page = MobileRememberPage {
            outcome,
            ..MobileRememberPage::missing(status)
        };
        if now >= authority.terms.until || !self.reader.current() {
            return page;
        }
        let end = match &authority.state {
            Bound::Listed(listed) => {
                page.offered = Some(true);
                page.view = Some(shown(listed));
                authority.terms.shown_until
            }
            Bound::Uncertain { .. } => authority.terms.until,
        };
        page.valid_for_millis =
            u64::try_from(end.saturating_duration_since(now).as_millis()).unwrap_or_default();
        page.review = Some(Arc::new(MobileRememberReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(authority)),
        }));
        page
    }
}

#[cfg(feature = "onion")]
fn list_from(offset: u16) -> AssistantMemoryAction {
    AssistantMemoryAction::Candidates {
        action: AssistantMemoryCandidateAction::List { offset },
    }
}

/// None if name, text or end date cannot be used.
#[cfg(feature = "onion")]
fn native_draft(
    draft: MobileRememberDraft,
    now: Timestamp,
) -> Option<AssistantMemoryCandidateDraft> {
    let valid_until = draft
        .valid_until
        .map(|end| end.parse::<Timestamp>())
        .transpose()
        .ok()?;
    let draft = AssistantMemoryCandidateDraft {
        fact: draft.fact,
        text: draft.text,
        sensitivity: native_sensitivity(draft.sensitivity),
        valid_until,
    };
    (draft.valid() && valid_until.is_none_or(|end| end > now)).then_some(draft)
}

#[cfg(feature = "onion")]
fn native_sensitivity(sensitivity: MobileSensitivity) -> AssistantSensitivity {
    match sensitivity {
        MobileSensitivity::Unspecified => AssistantSensitivity::Unspecified,
        MobileSensitivity::Normal => AssistantSensitivity::Normal,
        MobileSensitivity::Sensitive => AssistantSensitivity::Sensitive,
    }
}

#[cfg(feature = "onion")]
fn shown_draft(draft: &AssistantMemoryCandidateDraft) -> MobileRememberDraft {
    MobileRememberDraft {
        fact: draft.fact.clone(),
        text: draft.text.clone(),
        sensitivity: draft.sensitivity.into(),
        valid_until: draft.valid_until.map(|end| end.to_string()),
    }
}

#[cfg(feature = "onion")]
fn shown_role(role: AssistantHistoryRole) -> MobilePersonalUiaMessageRole {
    match role {
        AssistantHistoryRole::User => MobilePersonalUiaMessageRole::User,
        AssistantHistoryRole::Assistant => MobilePersonalUiaMessageRole::Assistant,
    }
}

#[cfg(feature = "onion")]
fn shown(listed: &Listed) -> MobileRememberView {
    let position = |index: usize| u32::try_from(index).ok();
    MobileRememberView {
        target: listed.target.as_ref().map(|target| MobileRememberTarget {
            space: target.space.clone(),
            shared: target.shared,
            learning: target.learning.into(),
            state: target.state.into(),
        }),
        remembers: listed.remembers,
        rows: listed.rows.iter().map(shown_row).collect(),
        more: listed.next_offset.is_some(),
        saved: listed
            .saved
            .iter()
            .map(|receipt| MobileRememberReceipt {
                key: receipt.id.to_string(),
                space: receipt.space.clone(),
                fact: receipt.fact.clone(),
                automatic: receipt.automatic,
                at: receipt.at.to_string(),
                undo: receipt.undo,
            })
            .collect(),
        subject: listed.subject.as_ref().map(|subject| {
            let (waiting, saved) = listed.found(&subject.item);
            // What already waits is newer than the message itself.
            let draft = waiting
                .and_then(|index| listed.rows.get(index))
                .map(|row| &row.draft)
                .or(subject.draft.as_ref());
            MobileRememberSubject {
                role: Some(shown_role(subject.role)),
                draft: draft.map(shown_draft),
                waiting: waiting.and_then(position),
                saved: saved.and_then(position),
            }
        }),
    }
}

#[cfg(feature = "onion")]
fn shown_row(row: &AssistantMemoryCandidateRow) -> MobileRememberRow {
    MobileRememberRow {
        key: row.id.to_string(),
        role: match &row.origin {
            AssistantMemoryCandidateOrigin::Message { role, .. } => Some(shown_role(*role)),
            AssistantMemoryCandidateOrigin::LookBack => None,
        },
        space: row.space.clone(),
        draft: shown_draft(&row.draft),
        reason: row.reason.into(),
        created: row.created.to_string(),
        expires_at: row.expires_at.to_string(),
    }
}

#[cfg(feature = "onion")]
impl From<AssistantMemoryCandidateState> for MobileRememberTargetState {
    fn from(state: AssistantMemoryCandidateState) -> Self {
        match state {
            AssistantMemoryCandidateState::Ready => Self::Ready,
            AssistantMemoryCandidateState::Offline => Self::Offline,
            AssistantMemoryCandidateState::NoRight => Self::NoRight,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantMemoryCandidateReason> for MobileRememberReason {
    fn from(reason: AssistantMemoryCandidateReason) -> Self {
        match reason {
            AssistantMemoryCandidateReason::Review => Self::Review,
            AssistantMemoryCandidateReason::NoTarget => Self::NoTarget,
            AssistantMemoryCandidateReason::Offline => Self::Offline,
            AssistantMemoryCandidateReason::NoRight => Self::NoRight,
            AssistantMemoryCandidateReason::Quoted => Self::Quoted,
            AssistantMemoryCandidateReason::Instruction => Self::Instruction,
            AssistantMemoryCandidateReason::Sensitive => Self::Sensitive,
            AssistantMemoryCandidateReason::LookBack => Self::LookBack,
            AssistantMemoryCandidateReason::NoRoom => Self::NoRoom,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{
        AssistantAvailability, AssistantHistoryMessage, AssistantInstanceRef, DefinitionRef,
    };
    use harw_types::ContentDigest;
    use jiff::SignedDuration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    type Action = AssistantMemoryCandidateAction;
    type Source = AssistantMemoryCandidateSource;
    type Reason = AssistantMemoryCandidateReason;

    fn item(id: &str) -> ItemId {
        ItemId::from_str(id)
    }

    fn native(text: &str) -> AssistantMemoryCandidateDraft {
        AssistantMemoryCandidateDraft {
            fact: "tea".into(),
            text: text.into(),
            sensitivity: AssistantSensitivity::Normal,
            valid_until: None,
        }
    }

    fn typed(text: &str) -> MobileRememberDraft {
        shown_draft(&native(text))
    }

    fn target() -> AssistantMemoryCandidateTarget {
        AssistantMemoryCandidateTarget {
            space: "ideas".into(),
            shared: false,
            selection: 3,
            learning: AssistantMemoryLearning::Manual,
            state: AssistantMemoryCandidateState::Ready,
        }
    }

    fn row(name: &str, message: Option<&str>, reason: Reason) -> AssistantMemoryCandidateRow {
        AssistantMemoryCandidateRow {
            id: ContentDigest::of(name.as_bytes()),
            origin: message.map_or(AssistantMemoryCandidateOrigin::LookBack, |id| {
                AssistantMemoryCandidateOrigin::Message {
                    item: item(id),
                    role: AssistantHistoryRole::User,
                }
            }),
            space: None,
            draft: native("Waiting text"),
            revision: 7,
            reason,
            created: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::UNIX_EPOCH + SignedDuration::from_hours(168),
        }
    }

    fn receipt(name: &str, message: Option<&str>, undo: bool) -> AssistantMemoryCandidateReceipt {
        AssistantMemoryCandidateReceipt {
            id: ContentDigest::of(name.as_bytes()),
            item: message.map(item),
            space: "ideas".into(),
            fact: "tea".into(),
            revision: 9,
            automatic: false,
            at: Timestamp::UNIX_EPOCH,
            undo,
        }
    }

    fn subject() -> Chosen {
        Chosen {
            item: item("m1"),
            role: AssistantHistoryRole::User,
            draft: Some(native("Green tea")),
        }
    }

    fn listed() -> Listed {
        Listed {
            target: Some(target()),
            remembers: true,
            rows: vec![
                row("a", None, Reason::LookBack),
                row("b", Some("m2"), Reason::Instruction),
            ],
            saved: vec![receipt("c", Some("m3"), true), receipt("d", None, false)],
            next_offset: None,
            subject: Some(subject()),
        }
    }

    fn decide(listed: &Listed, command: MobileRememberCommand) -> Result<Decision, Refused> {
        decision(listed, command, Timestamp::UNIX_EPOCH)
    }

    fn save(waiting: Option<u32>, text: &str) -> MobileRememberCommand {
        MobileRememberCommand::Save {
            waiting,
            draft: typed(text),
        }
    }

    fn later(waiting: Option<u32>, text: &str) -> MobileRememberCommand {
        MobileRememberCommand::Later {
            waiting,
            draft: typed(text),
        }
    }

    fn fixture() -> TestResult<(AssistantPresentationSnapshot, AssistantHistoryPage)> {
        let instance: AssistantInstanceRef = serde_json::from_value(serde_json::json!({
            "key": { "scope": {
                "issuer": "gateway", "issuer_key_fingerprint": vec![1;32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": "first" },
            "coordinator": { "node": "gateway", "key_fingerprint": vec![1;32], "epoch": 5 }
        }))?;
        let definition: DefinitionRef = serde_json::from_value(serde_json::json!({
            "id": "fixture", "revision": 3, "digest": "ab".repeat(32)
        }))?;
        let message = |id: &str, role, text: &str| AssistantHistoryMessage {
            id: item(id),
            role,
            text: text.into(),
            truncated: false,
        };
        let view = AssistantPresentationSnapshot {
            instance: instance.clone(),
            display_name: "Assistant".into(),
            description: None,
            avatar: None,
            definition,
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
            unread_count: Some(0),
        };
        let page = AssistantHistoryPage {
            instance,
            config_revision: NonZeroU64::MIN,
            messages: vec![
                message("m1", AssistantHistoryRole::User, "Green tea"),
                message(
                    "m2",
                    AssistantHistoryRole::User,
                    "/remember  Black coffee\n",
                ),
                message(
                    "m3",
                    AssistantHistoryRole::Assistant,
                    "/remember Black coffee",
                ),
                message(
                    "m4",
                    AssistantHistoryRole::Assistant,
                    &"x".repeat(harw_protocol::uia::ASSISTANT_MEMORY_BYTES + 1),
                ),
            ],
            next: None,
            submit_proof: None,
        };
        Ok((view, page))
    }

    #[test]
    fn a_change_repeats_exactly_the_revisions_of_the_page() -> TestResult {
        let listed = listed();
        assert!(matches!(
            decide(&listed, save(None, "Green tea")),
            Ok(Decision::Message { save: true, draft }) if draft == native("Green tea")
        ));
        assert!(matches!(
            decide(&listed, later(None, "Green tea")),
            Ok(Decision::Message { save: false, .. })
        ));
        let id = |name: &str| ContentDigest::of(name.as_bytes());
        assert!(matches!(
            decide(&listed, save(Some(0), "Waiting text")),
            Ok(Decision::Entry(Action::Remember {
                source: Source::Candidate { id: found }, space, selection: 3, expected: 0, ..
            })) if found == id("a") && space == "ideas"
        ));
        assert!(matches!(
            decide(&listed, later(Some(1), "Waiting text")),
            Ok(Decision::Entry(Action::Keep {
                source: Source::Candidate { id: found }, expected: 7, ..
            })) if found == id("b")
        ));
        assert!(matches!(
            decide(&listed, MobileRememberCommand::Discard { waiting: 1 }),
            Ok(Decision::Entry(Action::Dismiss { id: found, expected: 7 })) if found == id("b")
        ));
        assert!(matches!(
            decide(&listed, MobileRememberCommand::Undo { saved: 0 }),
            Ok(Decision::Entry(Action::Undo { id: found, expected: 9 })) if found == id("c")
        ));

        let (view, page) = fixture()?;
        let ready = target();
        assert!(matches!(
            from_message(&view, &page, &item("m1"), Some(&ready), native("Mint tea"))?,
            AssistantMemoryAction::Candidates {
                action: Action::Remember {
                    source: Source::Message { item: from, .. }, selection: 3, expected: 0, draft, ..
                }
            } if from == item("m1") && draft.text == "Mint tea"
        ));
        assert!(matches!(
            from_message(&view, &page, &item("m1"), None, native("Mint tea"))?,
            AssistantMemoryAction::Candidates {
                action: Action::Keep { expected: 0, .. }
            }
        ));
        // A message that is no longer visible is never confirmed.
        assert!(from_message(&view, &page, &item("m9"), None, native("Mint tea")).is_err());
        Ok(())
    }

    #[test]
    fn a_command_can_only_name_what_the_page_shows() {
        let mut listed = listed();
        for command in [
            save(Some(2), "Tea"),
            later(Some(2), "Tea"),
            MobileRememberCommand::Discard { waiting: 2 },
            MobileRememberCommand::Undo { saved: 2 },
            MobileRememberCommand::Repeat,
            MobileRememberCommand::Show,
        ] {
            assert_eq!(decide(&listed, command).err(), Some(Refused::Stale));
        }
        let undo = MobileRememberCommand::Undo { saved: 1 };
        assert_eq!(decide(&listed, undo).err(), Some(Refused::Missing));
        if let Some(subject) = &mut listed.subject {
            subject.draft = None;
        }
        assert_eq!(
            decide(&listed, save(None, "Tea")).err(),
            Some(Refused::Missing)
        );
        listed.subject = None;
        assert_eq!(
            decide(&listed, save(None, "Tea")).err(),
            Some(Refused::Stale)
        );
    }

    #[test]
    fn an_unavailable_target_only_lets_a_text_wait() {
        let mut page = listed();
        for state in [
            AssistantMemoryCandidateState::Offline,
            AssistantMemoryCandidateState::NoRight,
        ] {
            page.target = Some(AssistantMemoryCandidateTarget { state, ..target() });
            assert_eq!(
                decide(&page, save(None, "Tea")).err(),
                Some(Refused::Missing)
            );
            assert!(decide(&page, later(None, "Tea")).is_ok());
        }
        page.target = None;
        assert_eq!(
            decide(&page, save(Some(0), "Tea")).err(),
            Some(Refused::Missing)
        );
        assert!(decide(&page, later(Some(0), "Tea")).is_ok());

        let mut off = listed();
        off.target = Some(AssistantMemoryCandidateTarget {
            learning: AssistantMemoryLearning::Off,
            ..target()
        });
        let mut excluded = listed();
        excluded.remembers = false;
        for page in [off, excluded] {
            for command in [save(None, "Tea"), later(None, "Tea"), save(Some(0), "Tea")] {
                assert_eq!(decide(&page, command).err(), Some(Refused::Missing));
            }
            // Removing stays possible.
            assert!(decide(&page, MobileRememberCommand::Discard { waiting: 0 }).is_ok());
            assert!(decide(&page, MobileRememberCommand::Undo { saved: 0 }).is_ok());
        }
    }

    #[test]
    fn an_unusable_draft_is_refused_before_sending() {
        let listed = listed();
        // It reads like an order, so its text must change first.
        assert_eq!(
            decide(&listed, save(Some(1), "Waiting text")).err(),
            Some(Refused::Invalid)
        );
        assert!(decide(&listed, save(Some(1), "Another text")).is_ok());

        let edited = |edit: &dyn Fn(&mut MobileRememberDraft)| {
            let mut draft = typed("Green tea");
            edit(&mut draft);
            decide(
                &listed,
                MobileRememberCommand::Save {
                    waiting: None,
                    draft,
                },
            )
            .err()
        };
        assert_eq!(edited(&|_| {}), None);
        for name in ["", "Green Tea", "-tea"] {
            assert_eq!(
                edited(&|draft| draft.fact = name.into()),
                Some(Refused::Invalid)
            );
        }
        for text in [" \n", "a\u{202e}b", "x".repeat(3_073).as_str()] {
            assert_eq!(
                edited(&|draft| draft.text = text.into()),
                Some(Refused::Invalid)
            );
        }
        for end in ["1969-12-31T23:59:59Z", "1970-01-01T00:00:00Z", "tomorrow"] {
            assert_eq!(
                edited(&|draft| draft.valid_until = Some(end.into())),
                Some(Refused::Invalid)
            );
        }
        assert_eq!(
            edited(&|draft| draft.valid_until = Some("1970-01-02T00:00:00Z".into())),
            None
        );
    }

    #[test]
    fn only_the_identical_request_follows_an_unknown_outcome() -> TestResult {
        let (view, _) = fixture()?;
        let request = AssistantMemoryRequest {
            instance: view.instance,
            definition: view.definition,
            config_revision: view.config_revision,
            grant_revision: NonZeroU64::new(4).ok_or("grant")?,
            sharing_revision: NonZeroU64::new(5),
            action: AssistantMemoryAction::Candidates {
                action: Action::Undo {
                    id: ContentDigest::of(b"c"),
                    expected: 9,
                },
            },
        };
        let state = Bound::Uncertain {
            request: Box::new(request.clone()),
            subject: None,
        };
        assert!(repeated(&state, &MobileRememberCommand::Repeat) == Some(request));
        for command in [
            save(None, "Tea"),
            MobileRememberCommand::Undo { saved: 0 },
            MobileRememberCommand::More,
        ] {
            assert!(repeated(&state, &command).is_none());
        }
        let state = Bound::Listed(Box::new(listed()));
        assert!(repeated(&state, &MobileRememberCommand::Repeat).is_none());
        Ok(())
    }

    #[test]
    fn the_opened_message_is_found_by_its_item_or_by_its_entry() -> TestResult {
        let mut page = listed();
        assert_eq!(page.found(&item("m1")), (None, None));
        assert_eq!(page.found(&item("m2")), (Some(1), None));
        assert_eq!(page.found(&item("m3")), (None, Some(0)));
        page.saved.push(receipt("b", None, true));
        assert_eq!(page.found(&item("m2")), (Some(1), Some(2)));

        let view = shown(&page).subject.ok_or("subject")?;
        assert!(view.waiting.is_none() && view.saved.is_none());
        assert!(view.draft == Some(typed("Green tea")));
        page.subject = Some(Chosen {
            item: item("m2"),
            ..subject()
        });
        let view = shown(&page).subject.ok_or("subject")?;
        assert_eq!((view.waiting, view.saved), (Some(1), Some(2)));
        // The text that waits wins over the text of the message.
        assert!(view.draft == Some(typed("Waiting text")));
        Ok(())
    }

    #[test]
    fn a_draft_starts_with_the_whole_message_or_the_text_behind_the_command() -> TestResult {
        assert_eq!(directive("/remember tea"), Some("tea"));
        assert_eq!(directive("/remember\n tea\n"), Some("tea"));
        for text in ["/remembering x", " /remember x", "/remember", "/remember  "] {
            assert_eq!(directive(text), None);
        }
        let (mut view, page) = fixture()?;
        let draft = |view: &AssistantPresentationSnapshot, id: &str| {
            chosen(view, &page, &item(id)).map(|chosen| {
                let draft = chosen.draft?;
                Some((draft.fact, draft.text))
            })
        };
        let pair = |name: &str, text: &str| Ok(Some((name.to_owned(), text.to_owned())));
        assert_eq!(draft(&view, "m1"), pair("green-tea", "Green tea"));
        assert_eq!(draft(&view, "m2"), pair("black-coffee", "Black coffee"));
        // The same words of the assistant are ordinary text.
        assert_eq!(
            draft(&view, "m3"),
            pair("remember-black-coffee", "/remember Black coffee")
        );
        assert_eq!(draft(&view, "m4"), Ok(None));
        assert_eq!(draft(&view, "m9"), Err(Status::RefreshRequired));
        view.capabilities.pop();
        assert_eq!(draft(&view, "m1"), Err(Status::Denied));
        Ok(())
    }

    #[test]
    fn more_rows_are_added_once_and_only_up_to_the_limit() {
        let answer = |names: std::ops::Range<usize>, remembers| AssistantMemoryCandidateResult {
            target: None,
            remembers,
            rows: names
                .map(|index| row(&index.to_string(), None, Reason::LookBack))
                .collect(),
            next_offset: Some(6),
            saved: Vec::new(),
        };
        let mut page = Listed::new(answer(0..6, true), Some(subject()));
        page.append(answer(4..8, true));
        assert_eq!(page.rows.len(), 8);
        assert!(page.target.is_none() && page.subject.is_some());
        assert_eq!(page.next_offset, Some(6));
        page.append(answer(8..80, true));
        assert_eq!(page.rows.len(), ASSISTANT_MEMORY_CANDIDATES);
        assert_eq!(page.next_offset, None);
        page.append(answer(0..0, false));
        assert!(page.rows.is_empty() && !page.remembers);
    }

    #[test]
    fn every_reason_state_and_sensitivity_keeps_its_meaning() {
        use MobileRememberReason as Shown;
        for (reason, expected) in [
            (Reason::Review, Shown::Review),
            (Reason::NoTarget, Shown::NoTarget),
            (Reason::Offline, Shown::Offline),
            (Reason::NoRight, Shown::NoRight),
            (Reason::Quoted, Shown::Quoted),
            (Reason::Instruction, Shown::Instruction),
            (Reason::Sensitive, Shown::Sensitive),
            (Reason::LookBack, Shown::LookBack),
            (Reason::NoRoom, Shown::NoRoom),
        ] {
            assert_eq!(MobileRememberReason::from(reason), expected);
        }
        for (state, expected) in [
            (
                AssistantMemoryCandidateState::Ready,
                MobileRememberTargetState::Ready,
            ),
            (
                AssistantMemoryCandidateState::Offline,
                MobileRememberTargetState::Offline,
            ),
            (
                AssistantMemoryCandidateState::NoRight,
                MobileRememberTargetState::NoRight,
            ),
        ] {
            assert_eq!(MobileRememberTargetState::from(state), expected);
        }
        for sensitivity in [
            AssistantSensitivity::Unspecified,
            AssistantSensitivity::Normal,
            AssistantSensitivity::Sensitive,
        ] {
            assert_eq!(native_sensitivity(sensitivity.into()), sensitivity);
        }
    }

    #[test]
    fn a_refused_change_leaves_the_outcome_open() {
        for status in [Status::Revoked, Status::Denied, Status::Busy] {
            assert_eq!(refused(status, true), Status::Unconfirmed);
        }
        // These come before the request leaves.
        for status in [
            Status::RefreshRequired,
            Status::Unavailable,
            Status::Unsupported,
        ] {
            assert_eq!(refused(status, true), status);
        }
        assert_eq!(refused(Status::Revoked, false), Status::Unavailable);
        assert_eq!(refused(Status::Busy, false), Status::Busy);
        assert_eq!(refused(Status::Denied, false), Status::Denied);
    }

    #[test]
    fn only_an_answer_to_the_change_itself_is_an_outcome() {
        use MobileRememberOutcome as Outcome;
        let id = ContentDigest::of(b"a");
        let source = || Source::Candidate { id };
        let send = |action| AssistantMemoryAction::Candidates { action };
        let remember = send(Action::Remember {
            source: source(),
            space: "ideas".into(),
            selection: 3,
            expected: 0,
            draft: native("Tea"),
        });
        let keep = send(Action::Keep {
            source: source(),
            expected: 7,
            draft: native("Tea"),
        });
        let dismiss = send(Action::Dismiss { id, expected: 7 });
        let undo = send(Action::Undo { id, expected: 9 });
        let changed = |replay| AssistantMemoryResult::Changed {
            revision: 1,
            replay,
        };
        let conflict = |current_revision| AssistantMemoryResult::Conflict { current_revision };
        for replay in [false, true] {
            for (action, expected) in [
                (&remember, Outcome::Saved { replay }),
                (&keep, Outcome::Waiting { replay }),
                (&dismiss, Outcome::Discarded { replay }),
                (&undo, Outcome::Undone { replay }),
            ] {
                assert_eq!(outcome(action, &changed(replay)), Some(expected));
            }
        }
        assert_eq!(
            outcome(&remember, &conflict(Some(2))),
            Some(Outcome::NameTaken)
        );
        assert_eq!(outcome(&remember, &conflict(None)), Some(Outcome::Conflict));
        for action in [&keep, &dismiss, &undo] {
            assert_eq!(outcome(action, &conflict(Some(2))), Some(Outcome::Conflict));
        }
        assert_eq!(outcome(&list_from(0), &changed(false)), None);
        let overview = AssistantMemoryAction::Overview;
        assert_eq!(outcome(&overview, &conflict(None)), None);
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn a_memory_needs_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit
        .remember_facts(MobileRememberCommand::Load, None)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.offered.is_none() && page.view.is_none() && page.review.is_none());
}
