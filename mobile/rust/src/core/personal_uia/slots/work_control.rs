//! Starting, stopping, pausing, resuming and instructing a job. The owner
//! previews a change and confirms it. It is sent once, and afterwards only its
//! receipt is read. The app names a job by its opaque selector and a message
//! by the selector of the visible page, or in a named conversation by its
//! commit time. It never supplies a digest, a revision or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::{MobilePersonalUiaVisit, MobilePersonalUiaWorkKind, MobilePersonalUiaWorkState};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{
        PersonalUiaLane, PersonalUiaReader, history::VisibleNotes, settings::ReviewedOperation,
        valid_interval,
    },
    harw_protocol::uia::{
        ASSISTANT_WORK_INSTRUCTION_BYTES, AssistantCapability, AssistantHistoryMessage,
        AssistantHistoryRole, AssistantInstanceKey, AssistantPermissionsRequest, AssistantThreadId,
        AssistantWorkChange, AssistantWorkControlAction, AssistantWorkControlReply,
        AssistantWorkControlRequest, AssistantWorkControlResult, AssistantWorkControlTarget,
        AssistantWorkOperation, AssistantWorkOutcome, AssistantWorkReceipt, AssistantWorkRights,
    },
    harw_types::{ContentDigest, ItemId, SessionId, ThreadId},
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
/// Time to write a task or an instruction. The host checks the job or the
/// message again before each preview.
#[cfg(feature = "onion")]
const WRITING_MILLIS: u64 = 900_000;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkControlOperation {
    Start,
    Stop,
    /// One text for the next step of the job.
    Instruct,
    Pause,
    Resume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkControlOutcome {
    Started,
    /// Accepted only. This is no proof of a stop or a pause.
    Requested,
    /// Handed to the next step, which is no proof that it was followed.
    Delivered,
    Stopped,
    Paused,
    Resumed,
    AlreadyEnded,
    /// Nobody knows the effect. Never offer to repeat the change.
    Unknown,
}

/// Rights of this device over the work of this assistant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileWorkControlRights {
    pub start: bool,
    pub stop: bool,
    /// Also permits to pause and resume.
    pub steer: bool,
}

/// Only what is possible and permitted right now is true.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileWorkControlJob {
    /// Opaque selector. Never display it.
    pub work: String,
    pub kind: MobilePersonalUiaWorkKind,
    pub title: Option<String>,
    pub state: MobilePersonalUiaWorkState,
    pub revision: u64,
    pub can_stop: bool,
    pub can_instruct: bool,
    pub can_pause: bool,
    pub can_resume: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkControlCommand {
    /// Only the rights of this device.
    Load,
    /// `work` is the selector of a row of the work list.
    Open { work: String },
    /// `message` is the note selector of an own message on the visible page,
    /// or its commit time in a named conversation. `thread` is the shown
    /// conversation. None is the main one.
    Start {
        message: String,
        #[uniffi(default = None)]
        thread: Option<String>,
    },
    /// `text` belongs to a start or an instruction. `workspace` is a position
    /// on the page before and belongs only to a start.
    Preview {
        operation: MobileWorkControlOperation,
        text: Option<String>,
        workspace: Option<u32>,
    },
    /// Sends exactly the previewed change once.
    Confirm,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkControlResult {
    Rights,
    Job {
        job: MobileWorkControlJob,
    },
    Start {
        /// The own message as a first task. None if it is too long for one.
        task: Option<String>,
        /// Names the host has released for new work. Can be empty.
        workspaces: Vec<String>,
    },
    Review {
        operation: MobileWorkControlOperation,
        text: Option<String>,
        workspace: Option<String>,
        job: Option<MobileWorkControlJob>,
    },
    Receipt {
        operation: MobileWorkControlOperation,
        outcome: MobileWorkControlOutcome,
        /// Opaque selector of the job. Never display it.
        work: String,
        recorded_at: String,
    },
    /// The host writes a receipt before it acts, so nothing was done.
    NoReceipt,
    /// The job is no longer as shown. Nothing was changed.
    Conflict,
    /// The host did not permit this. Nothing was changed.
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileWorkControlReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

/// Names one confirmed change, also after a lost connection. It can only read
/// the receipt and never repeats the change.
#[derive(uniffi::Object)]
pub struct MobileWorkControlRequest {
    #[cfg(feature = "onion")]
    instance: AssistantInstanceKey,
    #[cfg(feature = "onion")]
    request_id: String,
}

#[derive(uniffi::Record)]
pub struct MobileWorkControlPage {
    pub status: Status,
    pub valid_for_millis: u64,
    /// None without an answer. That is not the same as no right.
    pub rights: Option<MobileWorkControlRights>,
    pub result: Option<MobileWorkControlResult>,
    /// Absent if nothing can follow. Present with the status `Busy` if the
    /// same preview may be asked for again.
    pub review: Option<Arc<MobileWorkControlReview>>,
    /// Present with a preview, so that it survives a lost confirmation, and
    /// after a confirmation without a final answer. Absent after a refused
    /// confirmation: that change was not sent.
    pub request: Option<Arc<MobileWorkControlRequest>>,
}

impl MobileWorkControlPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            rights: None,
            result: None,
            review: None,
            request: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Load`, `Open` and `Start` need no review. Any other command consumes
    /// the review of the page before, even if it fails.
    pub async fn work_control(
        &self,
        command: MobileWorkControlCommand,
        reviewed: Option<Arc<MobileWorkControlReview>>,
    ) -> MobileWorkControlPage {
        #[cfg(feature = "onion")]
        {
            self.control_work(command, reviewed)
                .await
                .unwrap_or_else(MobileWorkControlPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, reviewed);
            MobileWorkControlPage::missing(Status::Unsupported)
        }
    }

    /// Whether a confirmed change belongs to the assistant of this visit.
    pub fn follows_work_control(&self, request: Arc<MobileWorkControlRequest>) -> bool {
        #[cfg(feature = "onion")]
        {
            request.instance == self.reader.expected.key
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            false
        }
    }

    /// Reads what became of one confirmed change. Nothing is sent again. Like
    /// `Load` this never occupies the lane of a foreground read.
    pub async fn work_control_receipt(
        &self,
        request: Arc<MobileWorkControlRequest>,
    ) -> MobileWorkControlPage {
        #[cfg(feature = "onion")]
        {
            // The request stays readable whatever happens to this read.
            let mut page = self
                .read_receipt(&request)
                .await
                .unwrap_or_else(MobileWorkControlPage::missing);
            if !settled(&page) {
                page.request = Some(request);
            }
            page
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            MobileWorkControlPage::missing(Status::Unsupported)
        }
    }
}

/// Whether nothing more can become known about a confirmed change.
#[cfg(feature = "onion")]
fn settled(page: &MobileWorkControlPage) -> bool {
    page.result.as_ref().is_some_and(|result| {
        !matches!(
            result,
            MobileWorkControlResult::Receipt {
                outcome: MobileWorkControlOutcome::Requested,
                ..
            }
        )
    })
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    until: Instant,
    state: Bound,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    Job(Box<AssistantWorkControlTarget>),
    /// One complete own message, read from the visible page.
    Message {
        source: ItemId,
        digest: ContentDigest,
        /// The conversation of the message. None is the main one.
        thread: Option<String>,
        workspaces: Vec<String>,
    },
    Reviewed {
        change: AssistantWorkChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
}

#[cfg(feature = "onion")]
impl Bound {
    fn change(
        self,
        operation: MobileWorkControlOperation,
        text: Option<String>,
        workspace: Option<u32>,
    ) -> Option<AssistantWorkChange> {
        use MobileWorkControlOperation as Step;
        let change = match (self, operation, text, workspace) {
            (
                Self::Message {
                    source,
                    digest,
                    thread,
                    workspaces,
                },
                Step::Start,
                Some(objective),
                Some(index),
            ) => AssistantWorkChange::Admit {
                source,
                source_digest: digest,
                thread,
                objective,
                workspace: Some(workspaces.into_iter().nth(usize::try_from(index).ok()?)?),
            },
            (Self::Job(job), Step::Instruct, Some(text), None) if job.can_steer => {
                AssistantWorkChange::Steer {
                    work: job.work,
                    expected: job.revision,
                    lease_epoch: job.lease_epoch,
                    text,
                }
            }
            (Self::Job(job), Step::Stop, None, None) if job.can_cancel => {
                AssistantWorkChange::Cancel {
                    work: job.work,
                    expected: job.revision,
                    lease_epoch: job.lease_epoch,
                }
            }
            (Self::Job(job), Step::Pause, None, None) if job.can_pause => {
                AssistantWorkChange::Pause {
                    work: job.work,
                    expected: job.revision,
                    lease_epoch: job.lease_epoch,
                }
            }
            (Self::Job(job), Step::Resume, None, None) if job.can_resume => {
                AssistantWorkChange::Resume {
                    work: job.work,
                    expected: job.revision,
                    lease_epoch: job.lease_epoch,
                }
            }
            _ => return None,
        };
        change.validate().ok()?;
        Some(change)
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

/// The message a start comes from, with its conversation.
#[cfg(feature = "onion")]
struct OwnMessage {
    source: ItemId,
    text: String,
    thread: Option<String>,
}

/// The conversation of a start, which must be the shown one. An isolated
/// project starts no work, and no failure falls back to the main conversation.
#[cfg(feature = "onion")]
fn starting_thread(
    shown: Option<&ThreadId>,
    asked: Option<&str>,
) -> Result<Option<String>, Status> {
    if shown.map(ThreadId::as_str) != asked {
        return Err(Status::RefreshRequired);
    }
    let Some(id) = asked else {
        return Ok(None);
    };
    let thread = AssistantThreadId::parse(id).map_err(|_| Status::Denied)?;
    if thread.project_part().is_some() {
        return Err(Status::Denied);
    }
    Ok(Some(id.to_owned()))
}

/// The only own message with exactly this commit time, in the text form of
/// the visible page. A reply with the same time does not hide it.
#[cfg(feature = "onion")]
fn own_at<'a>(
    messages: &'a [AssistantHistoryMessage],
    times: Option<&[Timestamp]>,
    message: &str,
) -> Option<&'a str> {
    let times = times.filter(|times| times.len() == messages.len())?;
    let mut matching = messages.iter().zip(times).filter(|(row, time)| {
        row.role == AssistantHistoryRole::User && time.to_string() == message
    });
    let (row, _) = matching.next()?;
    matching.next().is_none().then(|| row.id.as_str())
}

/// The only message a start can come from: own, complete and on display.
#[cfg(feature = "onion")]
fn own_message(page: &VisibleNotes, selector: &str, thread: Option<String>) -> Option<OwnMessage> {
    let item = if page.thread.is_none() {
        page.item(selector)
    } else {
        // A message of a named conversation has no selector.
        own_at(&page.page.messages, page.recorded_at.as_deref(), selector)
    }?;
    let mut matching = page
        .page
        .messages
        .iter()
        .filter(|row| row.id.as_str() == item);
    let row = matching.next()?;
    (matching.next().is_none() && row.role == AssistantHistoryRole::User && !row.truncated).then(
        || OwnMessage {
            source: row.id.clone(),
            text: row.text.clone(),
            thread,
        },
    )
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The current grant and the time until this device must ask again.
    async fn work_grant(&self, lane: PersonalUiaLane) -> Result<(NonZeroU64, u64), Status> {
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
        Ok((
            permissions.grant_revision,
            valid_interval(permissions.checked_at, permissions.expires_at),
        ))
    }

    async fn send_work(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantWorkControlAction,
        operation: ReviewedOperation,
        lane: PersonalUiaLane,
    ) -> Result<AssistantWorkControlReply, Status> {
        let writing = action.writes();
        let request = AssistantWorkControlRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        self.reader
            .exchange_work_control(request, operation, lane)
            .await
            .map_err(|status| refused(status, writing))
    }

    fn work_review(&self, authority: Authority) -> Arc<MobileWorkControlReview> {
        Arc::new(MobileWorkControlReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(authority)),
        })
    }

    fn work_request(&self, request_id: String) -> Arc<MobileWorkControlRequest> {
        Arc::new(MobileWorkControlRequest {
            instance: self.reader.expected.key.clone(),
            request_id,
        })
    }

    /// Single use. Taken before any suspension.
    fn work_authority(
        &self,
        reviewed: Option<Arc<MobileWorkControlReview>>,
    ) -> Result<Authority, Status> {
        reviewed
            .filter(|review| review.reader.ptr_eq(&Arc::downgrade(&self.reader)))
            .and_then(|review| review.page.lock().ok().and_then(|mut slot| slot.take()))
            .filter(|saved| Instant::now() < saved.until)
            .ok_or(Status::RefreshRequired)
    }

    async fn control_work(
        &self,
        command: MobileWorkControlCommand,
        reviewed: Option<Arc<MobileWorkControlReview>>,
    ) -> Result<MobileWorkControlPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        match command {
            MobileWorkControlCommand::Load => self.look_at_work(None, None).await,
            MobileWorkControlCommand::Open { work } => self.look_at_work(Some(work), None).await,
            MobileWorkControlCommand::Start { message, thread } => {
                // Only a weak reference may outlive this block, or leaving the
                // page would go unnoticed.
                let own = {
                    let visible: Arc<VisibleNotes> = self
                        .visible_notes
                        .lock()
                        .ok()
                        .and_then(|page| page.clone())
                        .ok_or(Status::RefreshRequired)?;
                    let thread = starting_thread(visible.thread.as_ref(), thread.as_deref())?;
                    let own =
                        own_message(&visible, &message, thread).ok_or(Status::RefreshRequired)?;
                    (Arc::downgrade(&visible), own)
                };
                self.look_at_work(None, Some(own)).await
            }
            MobileWorkControlCommand::Preview {
                operation,
                text,
                workspace,
            } => {
                let saved = self.work_authority(reviewed)?;
                self.preview_work(saved, operation, text, workspace).await
            }
            MobileWorkControlCommand::Confirm => {
                let saved = self.work_authority(reviewed)?;
                self.confirm_work(saved).await
            }
        }
    }

    /// Reads the rights, one job or, for a message, the released workspaces.
    async fn look_at_work(
        &self,
        work: Option<String>,
        message: Option<(Weak<VisibleNotes>, OwnMessage)>,
    ) -> Result<MobileWorkControlPage, Status> {
        let started = Instant::now();
        let lane = if work.is_none() && message.is_none() {
            PersonalUiaLane::Alert
        } else {
            PersonalUiaLane::Activity
        };
        let (grant, budget) = self.work_grant(lane).await?;
        let until = Some(started + Duration::from_millis(budget.min(LEASE_MILLIS)));
        // Leaving the visible page before the read ends this start.
        let operation = match &message {
            Some((visible, _)) => ReviewedOperation::note(false, until, visible.clone()),
            None => (false, until).into(),
        };
        let action = AssistantWorkControlAction::Inspect { work };
        let reply = self.send_work(grant, action, operation, lane).await?;
        let (result, next) = opened(
            reply.result,
            reply.rights,
            message.map(|(_, message)| message),
        )?;
        let valid_for_millis = valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS);
        if Instant::now() >= started + Duration::from_millis(valid_for_millis)
            || !self.reader.current()
        {
            return Err(Status::RefreshRequired);
        }
        let review = next.map(|state| {
            self.work_review(Authority {
                grant,
                until: started + Duration::from_millis(budget.min(WRITING_MILLIS)),
                state,
            })
        });
        Ok(MobileWorkControlPage {
            status: Status::Ready,
            valid_for_millis,
            rights: Some(reply.rights.into()),
            result: Some(result),
            review,
            request: None,
        })
    }

    async fn preview_work(
        &self,
        saved: Authority,
        operation: MobileWorkControlOperation,
        text: Option<String>,
        workspace: Option<u32>,
    ) -> Result<MobileWorkControlPage, Status> {
        let started = Instant::now();
        let Authority {
            grant,
            until,
            state,
        } = saved;
        let change = state
            .clone()
            .change(operation, text.clone(), workspace)
            .ok_or(Status::RefreshRequired)?;
        let action = AssistantWorkControlAction::Preview {
            change: change.clone(),
        };
        let reply = match self
            .send_work(
                grant,
                action,
                (false, Some(until)).into(),
                PersonalUiaLane::Activity,
            )
            .await
        {
            Ok(reply) => reply,
            // Nothing was changed, so the same preview may be asked for again.
            Err(Status::Busy) => {
                return Ok(MobileWorkControlPage {
                    review: Some(self.work_review(Authority {
                        grant,
                        until,
                        state,
                    })),
                    ..MobileWorkControlPage::missing(Status::Busy)
                });
            }
            Err(status) => return Err(status),
        };
        let request_id = SessionId::new().as_str().to_owned();
        let (result, next, expires) = match reply.result {
            AssistantWorkControlResult::Review {
                review,
                review_until,
                target,
                workspace,
            } => (
                MobileWorkControlResult::Review {
                    operation,
                    text,
                    workspace,
                    job: target.map(|target| job(*target, reply.rights)),
                },
                Some(Bound::Reviewed {
                    change,
                    review,
                    review_until,
                    request_id: request_id.clone(),
                }),
                reply.expires_at.min(review_until),
            ),
            AssistantWorkControlResult::Conflict => {
                (MobileWorkControlResult::Conflict, None, reply.expires_at)
            }
            AssistantWorkControlResult::Protected => {
                (MobileWorkControlResult::Protected, None, reply.expires_at)
            }
            _ => return Err(Status::Unavailable),
        };
        let valid_for_millis = valid_interval(reply.checked_at, expires).min(LEASE_MILLIS);
        let until = until.min(started + Duration::from_millis(valid_for_millis));
        if Instant::now() >= until || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let request = next.is_some().then(|| self.work_request(request_id));
        Ok(MobileWorkControlPage {
            status: Status::Ready,
            valid_for_millis,
            rights: Some(reply.rights.into()),
            result: Some(result),
            review: next.map(|state| {
                self.work_review(Authority {
                    grant,
                    until,
                    state,
                })
            }),
            request,
        })
    }

    async fn confirm_work(&self, saved: Authority) -> Result<MobileWorkControlPage, Status> {
        let Bound::Reviewed {
            change,
            review,
            review_until,
            request_id,
        } = saved.state
        else {
            return Err(Status::RefreshRequired);
        };
        let request = self.work_request(request_id.clone());
        let action = AssistantWorkControlAction::Apply {
            request_id,
            change,
            review,
            review_until,
        };
        let sent = self
            .send_work(
                saved.grant,
                action,
                (true, Some(saved.until)).into(),
                PersonalUiaLane::Activity,
            )
            .await;
        match sent.and_then(answered) {
            Ok(page) if settled(&page) => Ok(page),
            Ok(page) => Ok(MobileWorkControlPage {
                request: Some(request),
                ..page
            }),
            // Only now can the change have taken effect without an answer.
            Err(Status::Unconfirmed) => Ok(MobileWorkControlPage {
                request: Some(request),
                ..MobileWorkControlPage::missing(Status::Unconfirmed)
            }),
            Err(status) => Err(status),
        }
    }

    async fn read_receipt(
        &self,
        request: &MobileWorkControlRequest,
    ) -> Result<MobileWorkControlPage, Status> {
        if !self.reader.current() || request.instance != self.reader.expected.key {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let lane = PersonalUiaLane::Alert;
        let (grant, budget) = self.work_grant(lane).await?;
        let until = started + Duration::from_millis(budget.min(LEASE_MILLIS));
        let action = AssistantWorkControlAction::Receipt {
            request_id: request.request_id.clone(),
        };
        let reply = self
            .send_work(grant, action, (false, Some(until)).into(), lane)
            .await?;
        answered(reply).map_err(|_| Status::Unavailable)
    }
}

/// What a read shows and what may follow it.
#[cfg(feature = "onion")]
fn opened(
    result: AssistantWorkControlResult,
    rights: AssistantWorkRights,
    message: Option<OwnMessage>,
) -> Result<(MobileWorkControlResult, Option<Bound>), Status> {
    Ok(match (result, message) {
        (
            AssistantWorkControlResult::View {
                target: Some(target),
                ..
            },
            None,
        ) => {
            let shown = job((*target).clone(), rights);
            (
                MobileWorkControlResult::Job { job: shown },
                Some(Bound::Job(target)),
            )
        }
        (
            AssistantWorkControlResult::View {
                target: None,
                workspaces,
            },
            Some(OwnMessage {
                source,
                text,
                thread,
            }),
        ) => {
            if !rights.admit {
                return Ok((MobileWorkControlResult::Protected, None));
            }
            let digest = ContentDigest::of(text.as_bytes());
            let shown = MobileWorkControlResult::Start {
                // A longer message leaves the task empty. It is never cut.
                task: (text.len() <= ASSISTANT_WORK_INSTRUCTION_BYTES).then_some(text),
                workspaces: workspaces.clone(),
            };
            let next = (!workspaces.is_empty()).then_some(Bound::Message {
                source,
                digest,
                thread,
                workspaces,
            });
            (shown, next)
        }
        (AssistantWorkControlResult::View { target: None, .. }, None) => {
            (MobileWorkControlResult::Rights, None)
        }
        (AssistantWorkControlResult::Protected, _) => (MobileWorkControlResult::Protected, None),
        _ => return Err(Status::Unavailable),
    })
}

/// The answer to a confirmation or a receipt read. An unexpected one proves
/// nothing about the change.
#[cfg(feature = "onion")]
fn answered(reply: AssistantWorkControlReply) -> Result<MobileWorkControlPage, Status> {
    let result = match reply.result {
        AssistantWorkControlResult::Receipt { receipt } => {
            let AssistantWorkReceipt {
                operation,
                outcome,
                work,
                recorded_at,
                ..
            } = *receipt;
            MobileWorkControlResult::Receipt {
                operation: operation.into(),
                outcome: outcome.into(),
                work,
                recorded_at: recorded_at.to_string(),
            }
        }
        AssistantWorkControlResult::NoReceipt => MobileWorkControlResult::NoReceipt,
        AssistantWorkControlResult::Conflict => MobileWorkControlResult::Conflict,
        AssistantWorkControlResult::Protected => MobileWorkControlResult::Protected,
        _ => return Err(Status::Unconfirmed),
    };
    Ok(MobileWorkControlPage {
        status: Status::Ready,
        valid_for_millis: valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS),
        rights: Some(reply.rights.into()),
        result: Some(result),
        review: None,
        request: None,
    })
}

#[cfg(feature = "onion")]
fn job(item: AssistantWorkControlTarget, rights: AssistantWorkRights) -> MobileWorkControlJob {
    MobileWorkControlJob {
        work: item.work,
        kind: item.kind.into(),
        title: item.title,
        state: item.state.into(),
        revision: item.revision,
        can_stop: item.can_cancel && rights.cancel,
        can_instruct: item.can_steer && rights.steer,
        can_pause: item.can_pause && rights.steer,
        can_resume: item.can_resume && rights.steer,
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkRights> for MobileWorkControlRights {
    fn from(item: AssistantWorkRights) -> Self {
        Self {
            start: item.admit,
            stop: item.cancel,
            steer: item.steer,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkOperation> for MobileWorkControlOperation {
    fn from(item: AssistantWorkOperation) -> Self {
        match item {
            AssistantWorkOperation::Admit => Self::Start,
            AssistantWorkOperation::Cancel => Self::Stop,
            AssistantWorkOperation::Steer => Self::Instruct,
            AssistantWorkOperation::Pause => Self::Pause,
            AssistantWorkOperation::Resume => Self::Resume,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkOutcome> for MobileWorkControlOutcome {
    fn from(item: AssistantWorkOutcome) -> Self {
        match item {
            AssistantWorkOutcome::Admitted => Self::Started,
            AssistantWorkOutcome::Requested => Self::Requested,
            AssistantWorkOutcome::Delivered => Self::Delivered,
            AssistantWorkOutcome::Cancelled => Self::Stopped,
            AssistantWorkOutcome::Paused => Self::Paused,
            AssistantWorkOutcome::Resumed => Self::Resumed,
            AssistantWorkOutcome::AlreadyTerminal => Self::AlreadyEnded,
            AssistantWorkOutcome::Unconfirmed => Self::Unknown,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{AssistantWorkKind, AssistantWorkState};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const ALL: AssistantWorkRights = AssistantWorkRights {
        admit: true,
        cancel: true,
        steer: true,
    };

    fn target() -> AssistantWorkControlTarget {
        AssistantWorkControlTarget {
            work: "w-1".into(),
            kind: AssistantWorkKind::Job,
            title: None,
            state: AssistantWorkState::Running,
            revision: 4,
            lease_epoch: 2,
            can_cancel: true,
            can_steer: false,
            can_pause: true,
            can_resume: false,
        }
    }

    fn message(thread: Option<&str>) -> Bound {
        Bound::Message {
            source: ItemId("personal-1".into()),
            digest: ContentDigest::of(b"Compare the offers"),
            thread: thread.map(str::to_owned),
            workspaces: vec!["notes".into()],
        }
    }

    fn row(id: &str, role: AssistantHistoryRole) -> AssistantHistoryMessage {
        AssistantHistoryMessage {
            id: ItemId(id.into()),
            role,
            text: "text".into(),
            truncated: false,
        }
    }

    fn page(result: Option<MobileWorkControlResult>) -> MobileWorkControlPage {
        MobileWorkControlPage {
            result,
            ..MobileWorkControlPage::missing(Status::Ready)
        }
    }

    fn receipt(outcome: MobileWorkControlOutcome) -> MobileWorkControlResult {
        MobileWorkControlResult::Receipt {
            operation: MobileWorkControlOperation::Stop,
            outcome,
            work: "w-1".into(),
            recorded_at: Timestamp::UNIX_EPOCH.to_string(),
        }
    }

    #[test]
    fn only_a_possible_change_of_the_opened_job_is_built() {
        use MobileWorkControlOperation as Step;
        let build = |step, text: Option<&str>| {
            Bound::Job(Box::new(target())).change(step, text.map(str::to_owned), None)
        };
        assert!(matches!(
            build(Step::Stop, None),
            Some(AssistantWorkChange::Cancel {
                expected: 4,
                lease_epoch: 2,
                ..
            })
        ));
        assert!(matches!(
            build(Step::Pause, None),
            Some(AssistantWorkChange::Pause { .. })
        ));
        assert!(build(Step::Resume, None).is_none());
        assert!(build(Step::Instruct, Some("Be brief")).is_none());
        assert!(build(Step::Stop, Some("Be brief")).is_none());
        assert!(build(Step::Start, Some("Be brief")).is_none());
    }

    #[test]
    fn new_work_needs_a_task_and_an_offered_workspace() {
        let build = |text: Option<&str>, workspace| {
            message(None).change(
                MobileWorkControlOperation::Start,
                text.map(str::to_owned),
                workspace,
            )
        };
        assert!(matches!(
            build(Some("Compare two offers"), Some(0)),
            Some(AssistantWorkChange::Admit { source_digest, workspace: Some(name), .. })
                if source_digest == ContentDigest::of(b"Compare the offers") && name == "notes"
        ));
        for (text, workspace) in [
            (Some("Compare"), None),
            (Some("Compare"), Some(1)),
            (Some(" "), Some(0)),
            (None, Some(0)),
        ] {
            assert!(build(text, workspace).is_none());
        }
    }

    #[test]
    fn a_start_names_the_conversation_of_its_message() {
        for named in [None, Some("thread-1")] {
            let change = message(named).change(
                MobileWorkControlOperation::Start,
                Some("Compare two offers".into()),
                Some(0),
            );
            assert!(matches!(
                change,
                Some(AssistantWorkChange::Admit { thread, .. }) if thread.as_deref() == named
            ));
        }
    }

    #[test]
    fn a_start_never_leaves_the_shown_conversation() -> TestResult {
        let shown = ThreadId::try_from_str("thread-1")?;
        assert_eq!(starting_thread(None, None), Ok(None));
        assert_eq!(
            starting_thread(Some(&shown), Some("thread-1")),
            Ok(Some("thread-1".to_owned()))
        );
        for (shown, asked) in [
            (None, Some("thread-1")),
            (Some(&shown), None),
            (Some(&shown), Some("thread-2")),
        ] {
            assert_eq!(starting_thread(shown, asked), Err(Status::RefreshRequired));
        }
        let id = format!("project-{}", "ab".repeat(32));
        let project = ThreadId::try_from_str(&id)?;
        assert_eq!(
            starting_thread(Some(&project), Some(id.as_str())),
            Err(Status::Denied)
        );
        Ok(())
    }

    #[test]
    fn a_commit_time_names_at_most_one_own_message() -> TestResult {
        use AssistantHistoryRole::{Assistant, User};
        let first: Timestamp = "2026-01-02T09:00:00Z".parse()?;
        let second: Timestamp = "2026-01-02T09:00:00.5Z".parse()?;
        let name = second.to_string();
        let rows = [row("item-1", User), row("reply-1", Assistant)];
        for times in [[second, first], [second, second]] {
            assert_eq!(own_at(&rows, Some(&times), &name), Some("item-1"));
        }
        assert_eq!(own_at(&rows, Some(&[first, second]), &name), None);
        assert_eq!(own_at(&rows, Some(&[second]), &name), None);
        assert_eq!(own_at(&rows, None, &name), None);
        let twice = [row("item-1", User), row("item-2", User)];
        assert_eq!(own_at(&twice, Some(&[second, second]), &name), None);
        Ok(())
    }

    #[test]
    fn a_refused_right_hides_the_change() {
        let shown = job(target(), ALL);
        assert!(shown.can_stop && shown.can_pause);
        assert!(!shown.can_instruct && !shown.can_resume);
        let refused = job(target(), AssistantWorkRights::default());
        assert!(!refused.can_stop && !refused.can_pause);

        let view = || AssistantWorkControlResult::View {
            target: None,
            workspaces: vec!["notes".into()],
        };
        let own = |text: &str| {
            Some(OwnMessage {
                source: ItemId("personal-1".into()),
                text: text.to_owned(),
                thread: Some("thread-1".into()),
            })
        };
        assert!(matches!(
            opened(view(), AssistantWorkRights::default(), own("Compare")),
            Ok((MobileWorkControlResult::Protected, None))
        ));
        assert!(matches!(
            opened(view(), ALL, own("Compare")),
            Ok((
                MobileWorkControlResult::Start { task: Some(_), .. },
                Some(Bound::Message { thread: Some(thread), .. }),
            )) if thread == "thread-1"
        ));
        assert!(matches!(
            opened(view(), ALL, None),
            Ok((MobileWorkControlResult::Rights, None))
        ));
        assert!(matches!(
            opened(view(), ALL, own(&"a".repeat(5_000))),
            Ok((MobileWorkControlResult::Start { task: None, .. }, _))
        ));
    }

    #[test]
    fn a_requested_or_lost_change_can_only_be_looked_up() {
        assert!(!settled(&page(None)));
        assert!(!settled(&page(Some(receipt(
            MobileWorkControlOutcome::Requested
        )))));
        for outcome in [
            MobileWorkControlOutcome::Stopped,
            MobileWorkControlOutcome::Unknown,
            MobileWorkControlOutcome::AlreadyEnded,
        ] {
            assert!(settled(&page(Some(receipt(outcome)))));
        }
        assert!(settled(&page(Some(MobileWorkControlResult::NoReceipt))));
    }

    #[test]
    fn a_refused_confirmation_leaves_the_outcome_open() {
        for status in [Status::Revoked, Status::Denied, Status::Busy] {
            assert_eq!(refused(status, true), Status::Unconfirmed);
        }
        assert_eq!(refused(Status::Revoked, false), Status::Unavailable);
        assert_eq!(refused(Status::Busy, false), Status::Busy);
        assert_eq!(refused(Status::Unavailable, true), Status::Unavailable);
    }
}
