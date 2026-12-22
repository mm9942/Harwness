//! Questions and approvals that the parked work of one personal instance waits
//! for. The job store is the only source of truth: nothing is cached, and an
//! answer applies to exactly the pause that was read and shown.
//!
//! A pause can be answered from a device only if its launch, its whole question
//! and the scope of the answer are proven. Every other pause is shown as one
//! that the owner answers on the coordinator. The caller holds the right to
//! observe the work, and for an answer exactly the right to answer.

use std::{cell::OnceCell, fs::File, path::Path, time::Duration};

use harw_ops::work_driver::{
    DEFAULT_WORK_DRIVER_WALL, WorkDriverRunInput, WorkDriverState, is_work_driver_job,
    personal::OWNER_PAUSE,
};
use harw_plan::FileGoalStore;
use harw_plan_bridge::{WorkerOutcome, WorkerState};
use harw_protocol::uia::{
    ASSISTANT_APPROVAL_QUESTION_BYTES, ASSISTANT_APPROVAL_SCOPE_BYTES,
    ASSISTANT_APPROVALS_PAGE_TEXT_BYTES, AssistantApprovalDecision as Verdict,
    AssistantApprovalEffect as Effect, AssistantApprovalKind as Kind,
    AssistantApprovalLocalReason as Local, AssistantApprovalRow, AssistantInstanceKey,
};
use harw_session_store::{CancelRequest, job_store::WorkDriverPause};
use harw_types::DeviceId;

use super::{
    ApprovalActor, ApprovedWorkDriver, ContentDigest, HostError, JobOutcome, JobState, JobStore,
    PersonalUiaRecord, SessionStoreError, StoredJob, Timestamp, VerifiedUserMembership, WorkId,
    control, list::WorkTarget, observe_linked, origin,
};
use crate::{chat_work_driver, personal_uia_tasks::WorkRequest};

/// Records read per source. A longer source is reported, never cut silently.
const MAX_SCAN: usize = 1024;
/// Titles and workspace names, the limit of the wire contract.
const MAX_LABEL_BYTES: usize = 256;
/// What the job worker puts before a question of the work.
const QUESTION_PREFIX: &str = "work_driver:NeedsInput: ";
/// A heartbeat or a reader can hold the job for a moment.
const ATTEMPTS: usize = 3;
const RETRY: Duration = Duration::from_millis(20);

pub(crate) struct Approvals<'a> {
    pub(crate) directory: &'a File,
    pub(crate) record: &'a PersonalUiaRecord,
    pub(crate) jobs: &'a JobStore,
    pub(crate) member: &'a dyn Fn(&DeviceId) -> Result<VerifiedUserMembership, HostError>,
}

/// The stored pause behind one answerable row. It never leaves this host.
pub(crate) struct Pause {
    /// The ID of the job store, from the same read as the shown row.
    approval_id: String,
    job: StoredJob,
    origin: DeviceId,
}

impl Pause {
    pub(crate) fn work(&self) -> &WorkId {
        &self.job.job.id
    }

    pub(crate) fn lease_epoch(&self) -> u64 {
        self.job.lease_epoch
    }

    /// The device whose approval started the work. Only its launch can start
    /// the worker again.
    pub(crate) fn origin(&self) -> &DeviceId {
        &self.origin
    }

    /// The time of a decision. A job never moves back in time.
    pub(crate) fn decided_at(&self, now: Timestamp) -> Timestamp {
        now.max(self.job.job.updated_at)
    }
}

/// One parked job. `pause` is present for exactly the answerable rows.
pub(crate) struct Open {
    pub(crate) row: AssistantApprovalRow,
    pause: Option<Pause>,
    /// Not everything about this pause could be read, so its ID can be another
    /// one than before although the pause still stands.
    pub(crate) doubtful: bool,
}

impl Open {
    /// The pause, if it is still the one that `approval_id` commits to.
    pub(crate) fn pause(&self, approval_id: &str) -> Option<&Pause> {
        self.pause
            .as_ref()
            .filter(|_| self.row.approval_id.as_deref() == Some(approval_id))
    }

    fn keep_local(&mut self, reason: Local) {
        self.row.approval_id = None;
        self.row.local_only = Some(reason);
        self.pause = None;
    }
}

pub(crate) struct Collected {
    pub(crate) open: Vec<Open>,
    /// False if an open pause may be missing.
    pub(crate) complete: bool,
}

/// One decision of a verified device, as its receipt records it.
#[derive(Clone, Copy)]
pub(crate) struct Decision<'a> {
    pub(crate) device: &'a DeviceId,
    pub(crate) verdict: Verdict,
    /// Fixed once, so that the store can prove this decision later.
    pub(crate) decided_at: Timestamp,
    /// Names the receipt.
    pub(crate) receipt: ContentDigest,
}

impl Decision<'_> {
    fn approver(&self) -> ApprovalActor {
        ApprovalActor::Operator {
            id: format!("personal-uia:{}", self.device.as_str()),
        }
    }

    fn denial(&self) -> String {
        format!(
            "Denied by the owner from the inbox, approval {}",
            self.receipt
        )
    }
}

/// What is known right after one answer was tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Accepted,
    /// Provably nothing was changed, and the shown pause no longer stands.
    Moved,
    /// Provably nothing was changed. The job or one of its sources was in use.
    Busy,
    Unknown,
}

/// What one linked job contributes.
struct Seen {
    open: Option<Open>,
    complete: bool,
}

/// Who gets the answer and what it covers.
struct Reach {
    kind: Kind,
    effect: Effect,
    scope: Result<String, Local>,
}

/// The work requests of one visit. None means that they are unreadable.
type Requests = OnceCell<Option<origin::Requests>>;

/// A label of a row. `Err` means that it could not be read, which is not the
/// same as a job without one.
type Label = Result<Option<String>, Unread>;

struct Unread;

fn unreadable() -> HostError {
    HostError::Storage("Personal UIA approvals are unavailable".into())
}

fn invalid_cursor() -> HostError {
    HostError::Protocol("invalid approval cursor".into())
}

fn digest(value: &impl serde::Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unreadable())
}

impl Approvals<'_> {
    /// Every parked job of this instance, except those that the owner paused.
    pub(crate) fn collect(
        &self,
        now: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Collected, HostError> {
        let linked = origin::linked_jobs(self.directory, self.record, MAX_SCAN)?;
        let mut found = Collected {
            open: Vec::new(),
            complete: !linked.truncated && !linked.damaged,
        };
        let requests = Requests::new();
        for link in &linked.jobs {
            if !attached() {
                return Err(HostError::Revoked);
            }
            let seen = self.look(link, now, &requests)?;
            found.complete &= seen.complete;
            found.open.extend(seen.open);
        }
        if !attached() {
            return Err(HostError::Revoked);
        }
        Ok(found)
    }

    /// The parked job which `approval_id` names, read again. Its pause may be
    /// another one by now, see [`Open::pause`].
    ///
    /// # Errors
    /// An unreadable source is an error, so `None` proves that no such job is
    /// parked.
    pub(crate) fn find(
        &self,
        approval_id: &str,
        now: Timestamp,
    ) -> Result<Option<Open>, HostError> {
        let (work, _) = approval_id.split_once('@').ok_or(HostError::Revoked)?;
        let linked = origin::linked_jobs(self.directory, self.record, MAX_SCAN)?;
        for link in &linked.jobs {
            if self.handle(&link.job)? != work {
                continue;
            }
            let seen = self.look(link, now, &Requests::new())?;
            return match seen.open {
                None if !seen.complete => Err(unreadable()),
                open => Ok(open),
            };
        }
        if linked.truncated || linked.damaged {
            return Err(unreadable());
        }
        Ok(None)
    }

    fn handle(&self, job: &WorkId) -> Result<String, HostError> {
        WorkTarget::Driver { job: job.clone() }.handle(&self.record.instance)
    }

    fn look(
        &self,
        link: &origin::JobLink,
        now: Timestamp,
        requests: &Requests,
    ) -> Result<Seen, HostError> {
        let Ok(Some(driver)) = observe_linked(self.jobs, link, now) else {
            return self.unverified(link, requests);
        };
        let job = driver.job;
        if job.job.state != JobState::Blocked || control::is_owner_pause(self.jobs, &job) {
            return Ok(Seen {
                open: None,
                complete: true,
            });
        }
        self.parked(job, now, requests).map(|open| Seen {
            complete: !open.doubtful,
            open: Some(open),
        })
    }

    /// A linked job that is not provably the approved one. It is shown only if
    /// its launch records are gone, and it is never left out silently.
    fn unverified(&self, link: &origin::JobLink, requests: &Requests) -> Result<Seen, HostError> {
        let nothing = |complete| {
            Ok(Seen {
                open: None,
                complete,
            })
        };
        let job = match self.jobs.get(&link.job) {
            Ok(job) if job.job.state == JobState::Blocked => job,
            Ok(_) | Err(SessionStoreError::JobNotFound { .. }) => return nothing(true),
            Err(_) => return nothing(false),
        };
        if !is_work_driver_job(&job)
            || chat_work_driver::personal_activity_binding(self.jobs, &link.job).is_ok()
        {
            return nothing(false);
        }
        let (question, _) = question(&job, None);
        let (mut row, _) = self.row(&job, question, requests)?;
        row.local_only = Some(Local::LaunchUnbound);
        Ok(Seen {
            open: Some(Open {
                row,
                pause: None,
                doubtful: true,
            }),
            complete: false,
        })
    }

    /// The caller proved that `job` is a parked job of this instance.
    fn parked(
        &self,
        job: StoredJob,
        now: Timestamp,
        requests: &Requests,
    ) -> Result<Open, HostError> {
        let read = match self.jobs.work_driver_pause(&job) {
            Ok(Some(pause)) => serde_json::from_slice::<WorkDriverState>(&pause.checkpoint)
                .map(|state| (pause.approval_id, state))
                .map_err(|_| Local::QuestionIncomplete),
            Ok(None) => Err(Local::LaunchUnbound),
            Err(_) => Err(Local::QuestionIncomplete),
        };
        // Proves the origin, its device, the link and the launch right now. The
        // error does not tell a refusal from a source that is only busy.
        let origin = match ApprovedWorkDriver::read(
            self.directory,
            self.record,
            self.jobs,
            &job.job.id,
            self.member,
        ) {
            Ok(approved) if approved.job == job => Some(approved.origin_member.device),
            _ => None,
        };
        let state = read.as_ref().ok().map(|(_, state)| state);
        let (question, unanswerable) = question(&job, state);
        let (mut row, labelled) = self.row(&job, question, requests)?;
        let doubtful =
            matches!(read, Err(Local::QuestionIncomplete)) || origin.is_none() || !labelled;
        let mut unreached = None;
        if let Some(state) = state {
            match reach(&job, state) {
                Some(reach) => {
                    row.kind = reach.kind;
                    row.effect = Some(reach.effect);
                    match reach.scope {
                        Ok(scope) => row.scope = Some(scope),
                        Err(reason) => unreached = Some(reason),
                    }
                }
                None => unreached = Some(Local::QuestionIncomplete),
            }
        }
        let ended = chat_work_driver::remaining_wall(&job).is_zero()
            || row.expires_at.is_some_and(|time| time <= now);
        let reason = read
            .as_ref()
            .err()
            .copied()
            .or(origin.is_none().then_some(Local::LaunchUnbound))
            .or(unanswerable)
            .or(unreached)
            .or(ended.then_some(Local::Expired));
        let pause = match (reason, read, origin) {
            (None, Ok((approval_id, _)), Some(origin)) => {
                row.approval_id = Some(self.approval_id(&row, &approval_id)?);
                Some(Pause {
                    approval_id,
                    job,
                    origin,
                })
            }
            (reason, ..) => {
                row.local_only = Some(reason.unwrap_or(Local::QuestionIncomplete));
                None
            }
        };
        Ok(Open {
            row,
            pause,
            doubtful,
        })
    }

    /// The fields every parked job has. It is neither answerable nor local yet.
    /// The flag is false if a label is missing only because it was unreadable.
    fn row(
        &self,
        job: &StoredJob,
        question: String,
        requests: &Requests,
    ) -> Result<(AssistantApprovalRow, bool), HostError> {
        let wall = job.job.budget.max_wall.unwrap_or(DEFAULT_WORK_DRIVER_WALL);
        let title = self.title(job);
        let workspace = self.workspace(&job.job.id, requests);
        let labelled = title.is_ok() && workspace.is_ok();
        let row = AssistantApprovalRow {
            work: self.handle(&job.job.id)?,
            approval_id: None,
            local_only: None,
            kind: Kind::Question,
            title: title.unwrap_or_default(),
            question,
            workspace: workspace.unwrap_or_default(),
            scope: None,
            effect: None,
            created_at: job.job.updated_at,
            expires_at: job.submitted_at.checked_add(wall).ok(),
        };
        Ok((row, labelled))
    }

    /// The first line of the message objective. Other goals are private to
    /// their project. Message work always has its goal, so a missing one is
    /// unreadable too.
    fn title(&self, job: &StoredJob) -> Label {
        let Ok(WorkDriverRunInput::Goal(input)) = WorkDriverRunInput::from_job(job) else {
            return Ok(None);
        };
        let Some(root) = chat_work_driver::message_goal_root(self.jobs, &input.goal_id) else {
            return Ok(None);
        };
        FileGoalStore::with_selected_snapshot(&root, &input.goal_id, |goal| {
            label(goal.statement.trim().lines().next()?)
        })
        .map_err(|_| Unread)
    }

    /// The name of the directory, never its path.
    fn workspace(&self, job: &WorkId, requests: &Requests) -> Label {
        let known = requests
            .get_or_init(|| WorkRequest::list(self.directory, self.record, MAX_SCAN).ok())
            .as_ref()
            .ok_or(Unread)?;
        match known.requests.iter().find(|request| request.work == *job) {
            Some(request) => Ok(Path::new(&request.content.workspace)
                .file_name()
                .and_then(|name| label(name.to_str()?))),
            // The request of this job may be the one that was not read.
            None if known.damaged || known.truncated => Err(Unread),
            None => Ok(None),
        }
    }

    /// Commits to everything the row shows. The ID of the store already commits
    /// to the job row, its launch and its checkpoint.
    fn approval_id(&self, row: &AssistantApprovalRow, store_id: &str) -> Result<String, HostError> {
        let digest = digest(&(
            "harw.personal-uia.approval/v1",
            &self.record.instance,
            store_id,
            (
                &row.work,
                row.kind,
                &row.title,
                &row.question,
                &row.workspace,
                &row.scope,
                row.effect,
                row.created_at,
                row.expires_at,
            ),
        ))?;
        Ok(format!("{}@{digest}", row.work))
    }

    /// Release the shown pause. The caller holds the answer right and wrote the
    /// receipt of `decision`.
    pub(crate) fn approve(&self, open: Open, decision: &Decision<'_>, note: Option<&str>) -> Act {
        self.act(open, |pause| {
            self.jobs
                .unblock_reviewed(
                    pause.work(),
                    Some(&pause.approval_id),
                    decision.decided_at,
                    decision.approver(),
                    note.map(str::to_owned),
                )
                .map(drop)
        })
    }

    /// End the job in the shown pause. The store accepts only the submitter as
    /// the actor of a stop, so the receipt records the device.
    pub(crate) fn deny(
        &self,
        open: Open,
        decision: &Decision<'_>,
        grant_expires_at: Timestamp,
    ) -> Act {
        self.act(open, |pause| {
            let work = pause.work();
            let fence = self
                .jobs
                .personal_driver_stop_review(&pause.job)?
                .ok_or_else(|| SessionStoreError::JobApprovalMismatch {
                    work_id: work.clone(),
                })?;
            self.jobs
                .stop_personal_driver(
                    work,
                    fence,
                    grant_expires_at,
                    &CancelRequest {
                        cancelled_at: decision.decided_at,
                        cancelled_by: pause.job.scope.submitter().clone(),
                        reason: decision.denial(),
                    },
                )
                .map(drop)
        })
    }

    /// Only an error that proves that nothing was written is tried again, and
    /// only while the same ID still stands.
    fn act(&self, mut open: Open, effect: impl Fn(&Pause) -> Result<(), SessionStoreError>) -> Act {
        let Some(id) = open.row.approval_id.clone() else {
            return Act::Moved;
        };
        // An ID that changed only because a source is unreadable proves nothing
        // about the pause.
        let gone = |open: &Open| if open.doubtful { Act::Busy } else { Act::Moved };
        for _ in 0..ATTEMPTS {
            let Some(pause) = open.pause(&id) else {
                return gone(&open);
            };
            match effect(pause) {
                Ok(()) => return Act::Accepted,
                Err(error) if moved(&error) => std::thread::sleep(RETRY),
                Err(_) => return Act::Unknown,
            }
            open = match self.find(&id, Timestamp::now()) {
                Ok(Some(next)) => next,
                Ok(None) => return Act::Moved,
                Err(_) => return Act::Busy,
            };
        }
        if open.pause(&id).is_some() {
            Act::Busy
        } else {
            gone(&open)
        }
    }

    /// Whether the store proves that exactly `decision` took effect on the
    /// pause of `lease_epoch`. Only the latest approval is kept, so `false`
    /// proves nothing.
    pub(crate) fn recorded(
        &self,
        work: &WorkId,
        lease_epoch: u64,
        decision: &Decision<'_>,
    ) -> Result<bool, HostError> {
        Ok(match decision.verdict {
            Verdict::Approve => self.jobs.get_approval(work)?.is_some_and(|approval| {
                approval.work_id == *work
                    && approval.approved_at == decision.decided_at
                    && approval.approved_by == decision.approver()
                    && approval.unblocked_lease_epoch == Some(lease_epoch)
            }),
            Verdict::Deny => match self.jobs.get(work) {
                Ok(job) => job
                    .cancellation
                    .is_some_and(|stop| stop.reason == decision.denial()),
                Err(SessionStoreError::JobNotFound { .. }) => false,
                Err(error) => return Err(error.into()),
            },
        })
    }
}

impl Collected {
    /// Fix what is true at `checked_at`. One row that contradicts it would void
    /// the whole reply, so such a row is dropped and no longer counted.
    pub(crate) fn settle(&mut self, checked_at: Timestamp) {
        for open in &mut self.open {
            if open.pause.is_some() && open.row.expires_at.is_some_and(|time| time <= checked_at) {
                open.keep_local(Local::Expired);
            }
        }
        let before = self.open.len();
        self.open.retain(|open| open.row.valid(checked_at));
        self.complete &= self.open.len() == before;
    }

    /// None means that the scan could not count them.
    pub(crate) fn pending(&self) -> Option<u32> {
        self.complete
            .then(|| u32::try_from(self.open.len()).ok())
            .flatten()
    }

    /// Newest pause first, strictly after the cursor. The handle breaks ties,
    /// so no row is lost or repeated between two pages of unchanged work.
    pub(crate) fn page(
        &self,
        instance: &AssistantInstanceKey,
        after: Option<&str>,
        limit: u8,
    ) -> Result<(Vec<AssistantApprovalRow>, Option<String>), HostError> {
        let after = after.map(|after| position(instance, after)).transpose()?;
        let mut rows: Vec<&AssistantApprovalRow> = self
            .open
            .iter()
            .map(|open| &open.row)
            .filter(|row| {
                after
                    .as_ref()
                    .is_none_or(|(time, work)| (row.created_at, &row.work) < (*time, work))
            })
            .collect();
        rows.sort_by(|left, right| {
            (right.created_at, &right.work).cmp(&(left.created_at, &left.work))
        });
        let mut shown: Vec<AssistantApprovalRow> = Vec::new();
        let mut text = 0;
        let mut more = false;
        for row in rows {
            text += row.text_bytes();
            if shown.len() == usize::from(limit) || text > ASSISTANT_APPROVALS_PAGE_TEXT_BYTES {
                more = true;
                break;
            }
            shown.push(row.clone());
        }
        let next = match shown.last() {
            Some(last) if more => Some(cursor(instance, last.created_at, &last.work)?),
            _ => None,
        };
        Ok((shown, next))
    }
}

/// Bound to the instance, so that it cannot continue a different list.
fn cursor(
    instance: &AssistantInstanceKey,
    created_at: Timestamp,
    work: &str,
) -> Result<String, HostError> {
    let time = u128::try_from(created_at.as_nanosecond()).map_err(|_| invalid_cursor())?;
    let handle = work.strip_prefix("w-").ok_or_else(invalid_cursor)?;
    let check = digest(&(
        "harw.personal-uia.approval-cursor/v1",
        instance,
        time.to_string(),
        work,
    ))?
    .to_string();
    let check = check.get(..32).ok_or_else(invalid_cursor)?;
    Ok(format!("a1-{time:032x}-{handle}-{check}"))
}

fn position(
    instance: &AssistantInstanceKey,
    after: &str,
) -> Result<(Timestamp, String), HostError> {
    let mut parts = after.split('-');
    let (Some("a1"), Some(time), Some(handle), Some(_), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(invalid_cursor());
    };
    let created_at = i128::from_str_radix(time, 16)
        .ok()
        .and_then(|time| Timestamp::from_nanosecond(time).ok())
        .ok_or_else(invalid_cursor)?;
    let work = format!("w-{handle}");
    if cursor(instance, created_at, &work)? != after {
        return Err(invalid_cursor());
    }
    Ok((created_at, work))
}

/// The question to show, and why it is not the whole question.
fn question(job: &StoredJob, state: Option<&WorkDriverState>) -> (String, Option<Local>) {
    let full = state.and_then(|state| state.paused_question.as_deref());
    let summary = match job
        .completion
        .as_ref()
        .map(|completion| &completion.outcome)
    {
        Some(JobOutcome::Blocked { reason }) => reason.as_str(),
        _ => "",
    };
    let text = full.unwrap_or(summary);
    // The completion has no mark for a clipped question. An exactly full one
    // that ends in the clipping sign may be shortened.
    let clipped = full.is_none()
        && text.chars().count() == WorkDriverPause::SUMMARY_CHARS
        && text.ends_with('…');
    let text = text.strip_prefix(QUESTION_PREFIX).unwrap_or(text);
    let shown = clean(text, ASSISTANT_APPROVAL_QUESTION_BYTES);
    // The control record of an owner pause can be damaged. An answer must not
    // release such a pause, because that needs the right to steer.
    let reason = if clipped || text.trim() == OWNER_PAUSE {
        Some(Local::QuestionIncomplete)
    } else if text.len() > ASSISTANT_APPROVAL_QUESTION_BYTES {
        Some(Local::QuestionTooLong)
    } else {
        (shown != text).then_some(Local::QuestionIncomplete)
    };
    (shown, reason)
}

/// What the job worker does with an answer in this state: a goal hands the note
/// to its blocked workers, everything else only checks again.
fn reach(job: &StoredJob, state: &WorkDriverState) -> Option<Reach> {
    let input = WorkDriverRunInput::from_job(job).ok()?;
    let asking = summaries(state.workers.iter().filter(|worker| {
        matches!(
            worker.last_result.as_ref().map(|result| &result.outcome),
            Some(WorkerOutcome::Blocked { .. })
        )
    }));
    let recheck = |scope| Reach {
        kind: Kind::Approval,
        effect: Effect::RecheckOnly,
        scope,
    };
    let planned = |plan: String, frozen: Option<&str>| {
        let whole = frozen
            .filter(|summary| !summary.trim().is_empty())
            .and_then(|summary| fitting(&format!("{plan}\n{summary}")).ok());
        whole.map_or_else(|| fitting(&plan), Ok)
    };
    Some(match &input {
        WorkDriverRunInput::Goal(_) if !asking.is_empty() => Reach {
            kind: Kind::Question,
            effect: Effect::NoteToWorkers,
            scope: if asking.iter().any(|summary| summary.trim().is_empty()) {
                Err(Local::QuestionIncomplete)
            } else {
                fitting(&asking.join("\n"))
            },
        },
        WorkDriverRunInput::Goal(input) => recheck(match &input.plan_id {
            Some(id) => planned(
                input
                    .plan_revision
                    .map_or_else(|| id.clone(), |revision| format!("{id}@{revision}")),
                input
                    .frozen_scope
                    .as_ref()
                    .map(|frozen| frozen.scope_summary.as_str()),
            ),
            None => fitting(&summaries(state.workers.iter()).join("\n"))
                .or_else(|_| fitting(&input.goal_id)),
        }),
        WorkDriverRunInput::Plan(input) => recheck(planned(
            format!("{}@{}", input.target.plan_id, input.target.plan_revision),
            Some(&input.frozen_scope.scope_summary),
        )),
    })
}

fn summaries<'a>(workers: impl Iterator<Item = &'a WorkerState>) -> Vec<&'a str> {
    workers
        .map(|worker| worker.scope.summary.as_str())
        .collect()
}

/// Only a scope that is shown unchanged and whole.
fn fitting(text: &str) -> Result<String, Local> {
    if text.len() > ASSISTANT_APPROVAL_SCOPE_BYTES {
        return Err(Local::QuestionTooLong);
    }
    let shown = clean(text, ASSISTANT_APPROVAL_SCOPE_BYTES);
    if shown != text {
        return Err(Local::QuestionIncomplete);
    }
    Ok(shown)
}

/// The text rule of the wire contract.
fn allowed(ch: char, multiline: bool) -> bool {
    !(ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')))
        && !matches!(
            ch,
            '\u{061c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}'
        )
}

/// Text that may be shown, never blank. A complete text comes back unchanged.
fn clean(text: &str, max: usize) -> String {
    let mut shown: String = text.chars().filter(|ch| allowed(*ch, true)).collect();
    if shown.len() > max {
        cut(&mut shown, max - '…'.len_utf8());
        shown.push('…');
    }
    if shown.trim().is_empty() {
        shown = "…".to_owned();
    }
    shown
}

/// One line of display text, or None if nothing is left of it.
fn label(text: &str) -> Option<String> {
    let mut shown: String = text.chars().filter(|ch| allowed(*ch, false)).collect();
    shown = shown.trim().to_owned();
    cut(&mut shown, MAX_LABEL_BYTES);
    let shown = shown.trim_end();
    (!shown.is_empty()).then(|| shown.to_owned())
}

fn cut(text: &mut String, max: usize) {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

/// Provably nothing was written, so the job may be read again. Every other
/// error leaves the outcome unknown.
fn moved(error: &SessionStoreError) -> bool {
    matches!(
        error,
        SessionStoreError::JobApprovalMismatch { .. }
            | SessionStoreError::JobLockContended { .. }
            | SessionStoreError::JobNotCancellable { .. }
            | SessionStoreError::JobAlreadyTerminal { .. }
            | SessionStoreError::JobNotBlocked { .. }
    )
}

/// Parked jobs of one assistant, without a worker process.
#[cfg(test)]
pub(crate) mod fixture {
    use std::{num::NonZeroU64, path::PathBuf};

    use harw_job_runtime::{Budget, Job, JobClaim, JobKind, JobScope, RetryPolicy};
    use harw_job_store::RecordStore;
    use harw_ops::work_driver::{
        WORK_DRIVER_INPUT_SCHEMA_VERSION, WORK_DRIVER_JOB_KIND, WORK_DRIVER_STATE_SCHEMA_VERSION,
        WorkDriverCaller, write_state_sidecar,
    };
    use harw_plan::{
        Criterion, Goal, GoalAction, GoalId, GoalStatus, GoalStore as _, VerificationStep,
    };
    use harw_protocol::uia::{AssistantInstanceId, AssistantScope, DefinitionRef};
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_session_store::{ClaimRequest, CompleteRequest, job_store::WORK_DRIVER_LAUNCHES};
    use harw_tui::WorkDriverLaunchPhase;
    use harw_types::{IngressSurface, ItemId, ModelId, NodeId, ProviderId, SessionId, TenantId};
    use jiff::SignedDuration;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        personal_uia_capabilities::{DetachedOrigin, owner_fingerprint},
        personal_uia_tasks::RequestContent,
    };

    pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    pub(crate) struct Fixture {
        pub(crate) temp: tempfile::TempDir,
        pub(crate) directory: File,
        pub(crate) record: PersonalUiaRecord,
        pub(crate) owner: VerifiedUserMembership,
        pub(crate) jobs: JobStore,
    }

    impl Fixture {
        pub(crate) fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let home = temp.path().join("home");
            let profile_name = harw_home::active_profile_name(&home);
            let jobs = JobStore::new(&harw_home::profile_dir(&home, &profile_name)?);
            let workspace = temp.path().join("workspace");
            std::fs::create_dir(&workspace)?;
            harw_home::trust::trust_project(&home, &workspace)?;
            let directory = File::open(temp.path())?;
            let tenant = TenantId::try_from_str("fixture-tenant")?;
            let owner = VerifiedUserMembership {
                user_id: "fixture-owner".into(),
                tenant: tenant.clone(),
                device: DeviceId::try_from_str("origin")?,
                node: NodeId::try_from_str("origin-node")?,
                key_fingerprint: [6; 32],
                issued_revision: 1,
            };
            let node = NodeId::try_from_str("coordinator")?;
            let record = PersonalUiaRecord {
                created_at: None,
                lifecycle: Default::default(),
                profile_policy: None,
                instance: AssistantInstanceKey {
                    instance_id: AssistantInstanceId::parse("personal")?,
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant,
                        user_id: owner.user_id.clone(),
                    },
                },
                coordinator_node: node,
                coordinator_key: [1; 32],
                canonical_session: SessionId::new(),
                definition: DefinitionRef {
                    id: "fixture.personal@1".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"definition"),
                },
                config_revision: NonZeroU64::MIN,
                model_route: Some(PersonalUiaModelRoute {
                    provider: ProviderId::try_from_str("fixture-provider")?,
                    model: ModelId::try_from_str("fixture-model")?,
                }),
            };
            Ok(Self {
                temp,
                directory,
                record,
                owner,
                jobs,
            })
        }

        pub(crate) fn with<T>(&self, run: impl FnOnce(&Approvals<'_>) -> T) -> T {
            run(&Approvals {
                directory: &self.directory,
                record: &self.record,
                jobs: &self.jobs,
                member: &|_| Ok(self.owner.clone()),
            })
        }

        pub(crate) fn collect(&self) -> Result<Collected, HostError> {
            self.with(|approvals| approvals.collect(Timestamp::now(), &|| true))
        }

        /// The only parked job.
        pub(crate) fn only(&self) -> TestResult<Open> {
            let mut found = self.collect()?;
            let open = found.open.pop().ok_or("no parked job")?;
            assert!(found.open.is_empty());
            assert!(open.row.valid(Timestamp::now()));
            Ok(open)
        }

        pub(crate) fn id(&self) -> TestResult<String> {
            Ok(self.only()?.row.approval_id.ok_or("the row is local")?)
        }

        /// One approved and linked job with the target of `target`.
        pub(crate) fn admit(&self, name: &str, target: Value) -> TestResult<WorkId> {
            let home = self.temp.path().join("home");
            let workspace = self.temp.path().join("workspace");
            let profile_name = harw_home::active_profile_name(&home);
            let detached = DetachedOrigin {
                device: self.owner.device.clone(),
                owner: owner_fingerprint(&self.owner)?,
                work: origin::WorkOrigin::new(&self.record, SessionId::new(), &home, &workspace)?,
                endpoint: ContentDigest::of(b"approved provider endpoint"),
            };
            let work = WorkId::from_str(format!(
                "work-driver-{}",
                ContentDigest::of(name.as_bytes())
            ));
            origin::publish(&self.directory, &self.record, &detached.work)?;
            chat_work_driver::bind_personal_route(&home, &profile_name, &work, &detached)?;
            chat_work_driver::personal_launcher(&home, profile_name, &workspace)(
                &work,
                WorkDriverLaunchPhase::Prepare,
            )?;
            origin::link_job(&self.directory, &detached.work, &work)?;
            let now = Timestamp::now();
            let mut job = Job::new(
                work.clone(),
                JobKind::Custom(WORK_DRIVER_JOB_KIND.to_owned()),
                Budget::unbounded(),
                RetryPolicy {
                    max_attempts: 1,
                    base_delay: SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            );
            job.mark_ready(now)?;
            let sandbox = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, &workspace)?;
            let local = crate::runtime_entry::local_principal(IngressSurface::Tui);
            let mut input = json!({
                "schema_version": WORK_DRIVER_INPUT_SCHEMA_VERSION,
                "requested_by": local.id(),
                "orchestrator_role": "user-interface",
                "spec": WorkDriverCaller::uia_default_spec(),
                "admitted_launch_digest": self
                    .jobs
                    .work_driver_launch_digest(&work)?
                    .ok_or("fixture launch absent")?,
            });
            for (key, value) in target.as_object().ok_or("fixture target")? {
                input[key.as_str()] = value.clone();
            }
            self.jobs.admit(&StoredJob {
                job,
                scope: JobScope::new(
                    sandbox.workspace().tenant().clone(),
                    sandbox.workspace().workspace().clone(),
                    ApprovalActor::Operator {
                        id: local.id().to_owned(),
                    },
                ),
                input,
                submitted_at: now,
                not_before: now,
                lease: None,
                lease_epoch: 0,
                completion: None,
                cancellation: None,
                revision: 0,
                trace: None,
            })?;
            Ok(work)
        }

        pub(crate) fn goal(&self, name: &str) -> TestResult<WorkId> {
            self.admit(name, json!({"goal_id": "private goal"}))
        }

        pub(crate) fn claim(&self, work: &WorkId) -> TestResult<JobClaim> {
            Ok(self.jobs.claim(
                work,
                &ClaimRequest {
                    worker_id: "fixture-worker".into(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )?)
        }

        /// What the worker does when it waits for an answer. A checkpoint
        /// without `question` is one of an older worker.
        pub(crate) fn pause(
            &self,
            claim: &JobClaim,
            question: Option<&str>,
            reason: String,
            workers: Value,
        ) -> TestResult {
            let work = &claim.token.work_id;
            let now = Timestamp::now();
            let mut state = json!({
                "schema_version": WORK_DRIVER_STATE_SCHEMA_VERSION,
                "work_id": work,
                "iteration": 0,
                "updated_at": now,
                "workers": workers,
                "paused_lease_epoch": claim.token.epoch,
            });
            if let Some(question) = question {
                state["paused_question"] = json!(question);
            }
            write_state_sidecar(&self.jobs, &claim.token, &serde_json::from_value(state)?)?;
            self.jobs.complete(
                work,
                &CompleteRequest {
                    token: claim.token.clone(),
                    completed_at: now,
                    outcome: JobOutcome::Blocked { reason },
                },
            )?;
            Ok(())
        }

        pub(crate) fn ask(&self, claim: &JobClaim, question: &str, workers: Value) -> TestResult {
            let full = format!("{QUESTION_PREFIX}{question}");
            self.pause(claim, Some(&full), WorkDriverPause::summary(&full), workers)
        }

        /// One parked goal whose only worker asks `question`.
        pub(crate) fn asking(&self, name: &str, question: &str) -> TestResult<WorkId> {
            let work = self.goal(name)?;
            self.ask(
                &self.claim(&work)?,
                question,
                worker("Write the draft", true),
            )?;
            Ok(work)
        }

        /// Parked work of one chat message with its goal and request, and the
        /// directory of that goal.
        pub(crate) fn message(&self, objective: &str) -> TestResult<PathBuf> {
            let goal = format!("message-{}", ContentDigest::of(objective.as_bytes()));
            let work = self.admit(objective, json!({"goal_id": goal}))?;
            let root = chat_work_driver::message_goal_root(&self.jobs, &goal).ok_or("goal root")?;
            let now = Timestamp::now();
            let time = harw_plan_bridge::offset_from_timestamp(now);
            FileGoalStore::new(&root)?.apply(
                GoalAction::Set {
                    goal: Goal {
                        id: GoalId::new(&goal),
                        revision: 1,
                        statement: objective.to_owned(),
                        non_goals: Vec::new(),
                        invariants: Vec::new(),
                        acceptance_criteria: vec![Criterion {
                            description: "complete".to_owned(),
                            verification: vec![VerificationStep::Manual {
                                note: "review".to_owned(),
                            }],
                        }],
                        constraints: Vec::new(),
                        open_questions: Vec::new(),
                        status: GoalStatus::Active,
                        plan_id: None,
                        plan_revision: None,
                        evidence: Vec::new(),
                        created_at: time,
                        updated_at: time,
                        tenant: None,
                    },
                },
                "human:fixture",
            )?;
            let workspace = self.temp.path().join("workspace");
            WorkRequest::new(
                objective,
                RequestContent {
                    instance: self.record.instance.clone(),
                    canonical_session: self.record.canonical_session.clone(),
                    owner: owner_fingerprint(&self.owner)?,
                    thread: None,
                    source: ItemId::from_str("message"),
                    source_digest: ContentDigest::of(b"text"),
                    objective: ContentDigest::of(objective.as_bytes()),
                    workspace: workspace.to_str().ok_or("workspace")?.to_owned(),
                },
                ContentDigest::of(b"workspace"),
                work.clone(),
                now,
            )
            .persist(&self.directory)?;
            self.ask(
                &self.claim(&work)?,
                "Which offer?",
                worker("Write the draft", true),
            )?;
            Ok(root)
        }

        /// The mode of the directory with the work requests. Only a private one
        /// is readable.
        pub(crate) fn requests_mode(&self, mode: u32) -> TestResult {
            use std::os::unix::fs::PermissionsExt as _;

            let path = self.temp.path().join("work-requests");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
            Ok(())
        }

        pub(crate) fn unbind_launch(&self, work: &WorkId) -> TestResult {
            RecordStore::<StoredJob>::open_existing_ambient(self.jobs.root())?
                .ok_or("job store")?
                .write_sidecar(WORK_DRIVER_LAUNCHES, work.as_str(), b"gone")?;
            Ok(())
        }

        /// Write a file that is no link of a job beside the real ones.
        pub(crate) fn damage_links(&self) -> TestResult {
            use std::os::unix::fs::PermissionsExt as _;

            let path = self.temp.path().join("work-origins/job-damaged.json");
            std::fs::write(&path, b"{}")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        }
    }

    /// The checkpoint entry of one worker.
    pub(crate) fn worker(summary: &str, blocked: bool) -> Value {
        let outcome = if blocked {
            json!({"outcome": "blocked", "reason": "private reason"})
        } else {
            json!({"outcome": "done"})
        };
        json!([{
            "worker_id": "worker-1",
            "scope": {"id": "draft", "summary": summary, "owned_paths": []},
            "attempts": 1,
            "last_result": {
                "outcome": outcome,
                "summary": "private summary",
                "artifacts": [],
                "suggested_next": null,
            },
            "context_tokens_used": 0,
            "cache_hit_ratio": null,
        }])
    }

    pub(crate) fn plan() -> Value {
        json!({
            "target": {"plan_id": "offer", "plan_revision": 5},
            "admitted_plan": {
                "schema_version": 1, "plan_id": "offer", "plan_revision": 5,
                "snapshot_digest": ContentDigest::of(b"private snapshot"),
            },
            "frozen_scope": {"plan_revision": 5, "scope_summary": "Compare the offers"},
        })
    }
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;
    use serde_json::json;

    use super::{
        fixture::{Fixture, TestResult, plan, worker},
        *,
    };

    fn approve<'a>(device: &'a DeviceId, receipt: &str) -> Decision<'a> {
        Decision {
            device,
            verdict: Verdict::Approve,
            decided_at: Timestamp::now(),
            receipt: ContentDigest::of(receipt.as_bytes()),
        }
    }

    #[test]
    fn a_parked_question_is_listed_with_its_exact_scope_and_times() -> TestResult {
        let host = Fixture::new()?;
        assert_eq!(host.collect()?.pending(), Some(0));
        let work = host.goal("job")?;
        assert_eq!(host.collect()?.pending(), Some(0));
        let claim = host.claim(&work)?;
        assert_eq!(host.collect()?.pending(), Some(0));
        host.ask(
            &claim,
            "Which offer?\nThe long one?",
            worker("Write the draft", true),
        )?;

        let row = host.only()?.row;
        let job = host.jobs.get(&work)?;
        assert_eq!(row.question, "Which offer?\nThe long one?");
        assert_eq!(row.scope.as_deref(), Some("Write the draft"));
        assert!(row.kind == Kind::Question && row.effect == Some(Effect::NoteToWorkers));
        assert!(row.local_only.is_none() && row.title.is_none() && row.workspace.is_none());
        assert_eq!(row.created_at, job.job.updated_at);
        assert_eq!(
            row.expires_at,
            Some(job.submitted_at.checked_add(DEFAULT_WORK_DRIVER_WALL)?)
        );
        let id = row.approval_id.ok_or("approval ID")?;
        assert!(id.starts_with(&row.work) && !id.contains(work.as_str()));
        let stored = host.jobs.work_driver_pause(&job)?.ok_or("pause")?;
        assert_ne!(id, stored.approval_id);
        // The same pause always has the same ID.
        assert_eq!(host.id()?, id);

        let device = host.owner.device.clone();
        let open = host.only()?;
        let act = host.with(|approvals| approvals.approve(open, &approve(&device, &id), None));
        assert_eq!(act, Act::Accepted);
        assert_eq!(host.collect()?.pending(), Some(0));
        Ok(())
    }

    #[test]
    fn a_pause_of_the_owner_is_no_question() -> TestResult {
        let host = Fixture::new()?;
        let work = host.goal("job")?;
        let claim = host.claim(&work)?;
        let held = host.with(|approvals| {
            control::Work {
                directory: approvals.directory,
                record: approvals.record,
                jobs: approvals.jobs,
                member: approvals.member,
            }
            .pause(
                &work,
                control::Attempt {
                    phase: control::Phase::Running,
                    lease_epoch: claim.token.epoch,
                },
                ContentDigest::of(b"pause"),
            )
        });
        assert_eq!(held, control::Act::Accepted);
        assert!(control::safe_point(&host.jobs, &claim.token, false).pause);
        host.pause(&claim, Some(OWNER_PAUSE), OWNER_PAUSE.to_owned(), json!([]))?;
        assert_eq!(host.collect()?.pending(), Some(0));

        // Without its control record the same text is never answerable here.
        let host = Fixture::new()?;
        let claim = host.claim(&host.goal("job")?)?;
        host.pause(&claim, Some(OWNER_PAUSE), OWNER_PAUSE.to_owned(), json!([]))?;
        let open = host.only()?;
        assert_eq!(open.row.local_only, Some(Local::QuestionIncomplete));
        assert!(open.row.approval_id.is_none() && open.pause.is_none());
        Ok(())
    }

    #[test]
    fn an_approval_releases_exactly_the_shown_pause_once() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let (open, again) = (host.only()?, host.only()?);
        let device = DeviceId::try_from_str("phone")?;
        let decision = approve(&device, &id);
        let epoch = open.pause(&id).ok_or("pause")?.lease_epoch();
        let recorded =
            |decision: &Decision<'_>| host.with(|all| all.recorded(&work, epoch, decision));
        assert!(!recorded(&decision)?);
        let act = |open| host.with(|all| all.approve(open, &decision, Some("The long one")));
        assert_eq!(act(open), Act::Accepted);
        let ready = host.jobs.get(&work)?;
        assert_eq!(ready.job.state, JobState::Ready);
        let approval = host.jobs.get_approval(&work)?.ok_or("approval")?;
        assert_eq!(approval.note.as_deref(), Some("The long one"));
        assert_eq!(approval.approved_by, decision.approver());
        assert!(recorded(&decision)?);
        let other = Decision {
            decided_at: decision
                .decided_at
                .checked_add(SignedDuration::from_nanos(1))?,
            ..decision
        };
        assert!(!recorded(&other)?);

        assert_eq!(act(again), Act::Moved);
        assert_eq!(host.jobs.get(&work)?, ready);

        // The same question again is another pause.
        host.ask(
            &host.claim(&work)?,
            "Which offer?",
            worker("Write the draft", true),
        )?;
        assert_ne!(host.id()?, id);
        let found = host.with(|all| all.find(&id, Timestamp::now()))?;
        assert!(found.is_some_and(|open| open.pause(&id).is_none()));
        Ok(())
    }

    #[test]
    fn an_id_of_another_instance_is_unknown() -> TestResult {
        let host = Fixture::new()?;
        host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let mut other = Fixture::new()?;
        other.record.instance.instance_id =
            harw_protocol::uia::AssistantInstanceId::parse("other")?;
        other.asking("job", "Which offer?")?;
        assert_ne!(other.id()?, id);
        assert!(other.with(|all| all.find(&id, Timestamp::now()))?.is_none());
        Ok(())
    }

    #[test]
    fn a_denial_ends_only_the_shown_pause() -> TestResult {
        let device = DeviceId::try_from_str("phone")?;
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let decision = Decision {
            verdict: Verdict::Deny,
            ..approve(&device, "receipt")
        };
        let deny = |open| host.with(|all| all.deny(open, &decision, Timestamp::MAX));
        let (open, late) = (host.only()?, host.only()?);
        assert_eq!(deny(open), Act::Accepted);
        let ended = host.jobs.get(&work)?;
        assert_eq!(ended.job.state, JobState::Cancelled);
        assert!(host.with(|all| all.recorded(&work, 1, &decision))?);
        assert_eq!(deny(late), Act::Moved);
        assert_eq!(host.jobs.get(&work)?, ended);

        // A local approval came first.
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let open = host.only()?;
        let job = host.jobs.get(&work)?;
        let pause = host.jobs.work_driver_pause(&job)?.ok_or("pause")?;
        host.jobs.unblock_reviewed(
            &work,
            Some(&pause.approval_id),
            Timestamp::now(),
            job.scope.submitter().clone(),
            None,
        )?;
        let act = host.with(|all| all.deny(open, &decision, Timestamp::MAX));
        assert_eq!(act, Act::Moved);
        assert_eq!(host.jobs.get(&work)?.job.state, JobState::Ready);
        assert!(!host.with(|all| all.recorded(&work, 1, &decision))?);
        Ok(())
    }

    #[test]
    fn an_expired_grant_cannot_deny() -> TestResult {
        let device = DeviceId::try_from_str("phone")?;
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let decision = Decision {
            verdict: Verdict::Deny,
            ..approve(&device, "receipt")
        };
        let open = host.only()?;
        let act = host.with(|all| all.deny(open, &decision, Timestamp::UNIX_EPOCH));
        assert_eq!(act, Act::Busy);
        assert_eq!(host.jobs.get(&work)?.job.state, JobState::Blocked);
        Ok(())
    }

    #[test]
    fn a_question_that_is_not_whole_is_answered_only_locally() -> TestResult {
        let long = "x".repeat(ASSISTANT_APPROVAL_QUESTION_BYTES + 1);
        for (question, reason) in [
            (long.as_str(), Local::QuestionTooLong),
            ("Send \u{202e}now?", Local::QuestionIncomplete),
            ("Send\u{7} now?", Local::QuestionIncomplete),
        ] {
            let host = Fixture::new()?;
            host.asking("job", question)?;
            let row = host.only()?.row;
            assert_eq!(row.local_only, Some(reason));
            assert!(row.approval_id.is_none());
            assert_eq!(host.collect()?.pending(), Some(1));
        }

        // An older worker kept only the summary, which may be clipped.
        let full = "y".repeat(WorkDriverPause::SUMMARY_CHARS + 1);
        for (reason, local) in [
            (
                WorkDriverPause::summary(&full),
                Some(Local::QuestionIncomplete),
            ),
            (format!("{QUESTION_PREFIX}Which offer?"), None),
        ] {
            let host = Fixture::new()?;
            let claim = host.claim(&host.goal("job")?)?;
            host.pause(&claim, None, reason, worker("Write the draft", true))?;
            assert_eq!(host.only()?.row.local_only, local);
        }
        Ok(())
    }

    #[test]
    fn a_scope_that_cannot_be_shown_whole_is_local() -> TestResult {
        let long = "x".repeat(ASSISTANT_APPROVAL_SCOPE_BYTES + 1);
        for (summary, reason) in [
            (long.as_str(), Local::QuestionTooLong),
            (" ", Local::QuestionIncomplete),
        ] {
            let host = Fixture::new()?;
            let claim = host.claim(&host.goal("job")?)?;
            host.ask(&claim, "Which offer?", worker(summary, true))?;
            let row = host.only()?.row;
            assert_eq!(row.local_only, Some(reason));
            assert!(row.scope.is_none() && row.approval_id.is_none());
        }
        Ok(())
    }

    #[test]
    fn a_missing_launch_or_member_is_local() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let refused = Approvals {
            directory: &host.directory,
            record: &host.record,
            jobs: &host.jobs,
            member: &|_| Err(HostError::NotFound),
        }
        .collect(Timestamp::now(), &|| true)?;
        assert!(matches!(
            refused.open.as_slice(),
            [open] if open.row.local_only == Some(Local::LaunchUnbound)
                && open.pause.is_none()
                && open.doubtful
        ));
        assert_eq!(refused.pending(), None);

        host.unbind_launch(&work)?;
        let found = host.collect()?;
        assert_eq!(found.pending(), None);
        assert!(matches!(
            found.open.as_slice(),
            [open] if open.row.local_only == Some(Local::LaunchUnbound) && open.doubtful
        ));
        Ok(())
    }

    #[test]
    fn a_label_that_cannot_be_read_is_not_a_missing_one() -> TestResult {
        let host = Fixture::new()?;
        let goal = host.message("Compare the offers\nin detail")?;
        let row = host.only()?.row;
        assert_eq!(row.title.as_deref(), Some("Compare the offers"));
        assert_eq!(row.workspace.as_deref(), Some("workspace"));
        assert_eq!(host.collect()?.pending(), Some(1));
        let id = host.id()?;

        // Somebody writes the goal right now.
        let writer = File::open(goal.join(".goal-store.lock"))?;
        writer.lock()?;
        let open = host.only()?;
        assert!(open.row.title.is_none() && open.doubtful && open.pause(&id).is_none());
        assert_eq!(host.collect()?.pending(), None);
        drop(writer);
        assert_eq!(host.id()?, id);

        host.requests_mode(0o755)?;
        let open = host.only()?;
        assert!(open.row.workspace.is_none() && open.doubtful && open.pause(&id).is_none());
        assert_eq!(host.collect()?.pending(), None);
        host.requests_mode(0o700)?;
        assert_eq!(host.id()?, id);
        Ok(())
    }

    #[test]
    fn a_used_up_time_budget_leaves_nothing_to_approve() -> TestResult {
        let host = Fixture::new()?;
        host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let end = host.only()?.row.expires_at.ok_or("expiry")?;
        let open = host
            .with(|all| all.find(&id, end))?
            .ok_or("the job is still parked")?;
        assert_eq!(open.row.local_only, Some(Local::Expired));
        assert!(open.pause(&id).is_none());
        // It can also end between the read and the answer.
        let mut found = host.collect()?;
        found.settle(end);
        assert_eq!(found.pending(), Some(1));
        assert!(matches!(
            found.open.as_slice(),
            [open] if open.row.local_only == Some(Local::Expired) && open.row.valid(end)
        ));
        Ok(())
    }

    #[test]
    fn without_a_blocked_worker_an_approval_only_checks_again() -> TestResult {
        for (target, workers, scope) in [
            (plan(), json!([]), "offer@5\nCompare the offers"),
            // Nobody in a plan-only run reads the note.
            (plan(), worker("Write", true), "offer@5\nCompare the offers"),
            (json!({"goal_id": "goal"}), worker("Write", false), "Write"),
            (json!({"goal_id": "goal"}), json!([]), "goal"),
        ] {
            let host = Fixture::new()?;
            let claim = host.claim(&host.admit("job", target)?)?;
            host.ask(&claim, "The check failed. Continue?", workers)?;
            let row = host.only()?.row;
            assert!(row.kind == Kind::Approval && row.effect == Some(Effect::RecheckOnly));
            assert_eq!(row.scope.as_deref(), Some(scope));
            assert!(row.approval_id.is_some());
        }
        Ok(())
    }

    #[test]
    fn pages_are_stable_and_bound_to_the_instance() -> TestResult {
        let host = Fixture::new()?;
        for index in 0..5 {
            host.asking(&format!("job {index}"), "Which offer?")?;
        }
        let mut found = host.collect()?;
        found.settle(Timestamp::now());
        assert_eq!(found.pending(), Some(5));
        let instance = &host.record.instance;
        let mut after: Option<String> = None;
        let mut seen = Vec::new();
        loop {
            let (rows, next) = found.page(instance, after.as_deref(), 2)?;
            assert!(!rows.is_empty() && rows.len() <= 2);
            seen.extend(rows.into_iter().map(|row| (row.created_at, row.work)));
            let Some(next) = next else { break };
            after = Some(next);
        }
        assert_eq!(seen.len(), 5);
        assert!(seen.windows(2).all(|pair| pair[0] > pair[1]));

        let cursor = after.ok_or("cursor")?;
        let mut other = instance.clone();
        other.instance_id = harw_protocol::uia::AssistantInstanceId::parse("other")?;
        for (instance, cursor) in [
            (&other, cursor.as_str()),
            (instance, "a1-0-0-0"),
            (instance, "c1"),
        ] {
            assert!(matches!(
                found.page(instance, Some(cursor), 2),
                Err(HostError::Protocol(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn a_page_ends_before_its_text_budget() -> TestResult {
        let host = Fixture::new()?;
        let question = "x".repeat(ASSISTANT_APPROVAL_QUESTION_BYTES - 1);
        for index in 0..3 {
            host.asking(&format!("job {index}"), &question)?;
        }
        let found = host.collect()?;
        let (rows, next) = found.page(&host.record.instance, None, 8)?;
        assert!(!rows.is_empty() && rows.len() < 3 && next.is_some());
        let text: usize = rows.iter().map(AssistantApprovalRow::text_bytes).sum();
        assert!(text <= ASSISTANT_APPROVALS_PAGE_TEXT_BYTES);
        Ok(())
    }

    #[test]
    fn a_damaged_link_is_never_an_empty_list() -> TestResult {
        let host = Fixture::new()?;
        host.asking("job", "Which offer?")?;
        let id = host.id()?;
        host.damage_links()?;
        let found = host.collect()?;
        assert_eq!((found.open.len(), found.pending()), (1, None));
        // The job itself is still found, but an absent one is not proven.
        assert!(host.with(|all| all.find(&id, Timestamp::now()))?.is_some());
        let absent = format!("w-{}@{}", "0".repeat(64), "0".repeat(64));
        assert!(
            host.with(|all| all.find(&absent, Timestamp::now()))
                .is_err()
        );
        assert!(matches!(
            host.with(|all| all.collect(Timestamp::now(), &|| false)),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn display_text_is_cut_at_a_character() {
        assert_eq!(clean("a\u{0}b", 8), "ab");
        assert_eq!(clean("\u{202e}", 8), "…");
        assert_eq!(clean("ääää", 7), "ää…");
        assert_eq!(
            label(" Release\tnotes \u{2028}"),
            Some("Releasenotes".into())
        );
        assert_eq!(label("\u{202e} "), None);
        assert_eq!(label(&"ä".repeat(200)).map(|text| text.len()), Some(256));
    }
}
