//! Durable work from one message of the personal chat.
//!
//! [`admit`] turns a confirmed request of the owner into exactly one WorkDriver
//! job with its own private goal, and [`receipt`] reads the outcome again after
//! a lost reply or a restart. A job of this module is listed, stopped and
//! retired like the work of `harw uia work`.
//!
//! Order of the durable writes: private goal, request record, job link, launch
//! approval, job, admitted marker. An interruption before the job is finished
//! by the same request ID. A marker without its job means that the outcome is
//! unknown, and such a request is never admitted again.

use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_job_runtime::{JobState, StoredJob};
use harw_job_store::mechanics::is_terminal;
use harw_protocol::uia::{
    ASSISTANT_WORK_INSTRUCTION_BYTES, AssistantInstanceKey, AssistantThreadId,
    is_personal_author_item_id,
};
use harw_runtime::EntryKind;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_session_store::{JobStore, SessionStoreError};
use harw_tui::WorkDriverLaunchPhase;
use harw_types::{ContentDigest, IngressSurface, ItemId, SessionId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    chat_work_driver::{personal_activity_route, personal_launcher, recover_personal_ready},
    personal_uia_capabilities::DetachedOrigin,
    personal_uia_grant::Target,
    personal_uia_provision::open_private,
    runtime_entry::{local_principal, runtime_spec},
};

mod job;
mod source;
pub(crate) use source::starting_session;

const MAX_REQUEST_ID_BYTES: usize = 96;
/// Requests read at once when a restarted host looks for unfinished work.
const MAX_RECOVERED: usize = 4096;

/// The owner's message that asked for the work.
pub(crate) struct MessageSource {
    pub(crate) message: ItemId,
    pub(crate) digest: ContentDigest,
    pub(crate) thread: Option<String>,
}

pub(crate) struct TaskSpec {
    pub(crate) objective: String,
    /// The canonical path which the caller resolved from a host-issued name.
    pub(crate) workspace: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskState {
    Admitted,
    /// Whether the job exists or ran is unknown. It is not admitted again.
    Unconfirmed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskReceipt {
    pub(crate) request_id: String,
    pub(crate) work: WorkId,
    pub(crate) state: TaskState,
    /// `None` means that no job was read. Zero is a real revision.
    pub(crate) revision: Option<u64>,
    pub(crate) recorded_at: Timestamp,
    /// An earlier call with this request ID wrote the record.
    pub(crate) replay: bool,
}

impl TaskReceipt {
    fn new(request_id: &str, request: &WorkRequest, job: Option<&StoredJob>, replay: bool) -> Self {
        Self {
            request_id: request_id.to_owned(),
            work: request.work.clone(),
            state: match job {
                Some(_) => TaskState::Admitted,
                None => TaskState::Unconfirmed,
            },
            revision: job.map(|job| job.revision),
            recorded_at: request.recorded_at,
            replay,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Admission {
    Receipt(TaskReceipt),
    /// The request ID already belongs to other content. Nothing was written.
    Conflict,
}

/// Runs the callback only while the caller's admission right is current, in
/// the shape of `AssistantGrantAuthority::with_current_delivery`.
pub(crate) type Right<'a> =
    &'a dyn Fn(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError>;

/// What one request ID stands for, without the text of message or objective.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestContent {
    pub(crate) instance: AssistantInstanceKey,
    pub(crate) canonical_session: SessionId,
    pub(crate) owner: ContentDigest,
    pub(crate) thread: Option<String>,
    pub(crate) source: ItemId,
    pub(crate) source_digest: ContentDigest,
    pub(crate) objective: ContentDigest,
    pub(crate) workspace: String,
}

impl RequestContent {
    fn new(target: &Target, source: &MessageSource, spec: &TaskSpec) -> Result<Self, HostError> {
        let record = target.record();
        Ok(Self {
            instance: record.instance.clone(),
            canonical_session: record.canonical_session.clone(),
            owner: DetachedOrigin::owner_of(target).map_err(|_| HostError::Revoked)?,
            thread: source.thread.clone(),
            source: source.message.clone(),
            source_digest: source.digest,
            objective: ContentDigest::of(spec.objective.as_bytes()),
            workspace: spec
                .workspace
                .to_str()
                .ok_or_else(unavailable_workspace)?
                .to_owned(),
        })
    }

    pub(crate) fn same_instance(&self, record: &PersonalUiaRecord) -> bool {
        self.instance == record.instance && self.canonical_session == record.canonical_session
    }
}

/// The immutable record of one request. Its storage lies beside the work
/// origins in `personal_uia_capabilities::origin`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkRequest {
    pub(crate) version: u8,
    /// Digest of the request ID, which also names the file.
    pub(crate) request: ContentDigest,
    pub(crate) content: RequestContent,
    /// Identity and trust of the workspace when the request was recorded.
    pub(crate) workspace: ContentDigest,
    pub(crate) work: WorkId,
    pub(crate) recorded_at: Timestamp,
}

/// Admit one job for a message, or return the receipt of the same request.
///
/// This builds a runtime and blocks, so it must run on a blocking thread. The
/// caller supplies the right in `within_right`. Nothing here picks or widens
/// one.
///
/// # Errors
/// Refuses a revoked right, paused new work, a message which is not exactly the
/// named one, and a workspace or model route which is not available for work.
pub(crate) fn admit(
    target: &Arc<Target>,
    source: &MessageSource,
    spec: &TaskSpec,
    request_id: &str,
    within_right: Right<'_>,
) -> Result<Admission, HostError> {
    admit_with(target, source, spec, request_id, within_right, &start)
}

/// [`admit`] with a replaceable start of the worker process, which runs after
/// every lock was released.
pub(crate) fn admit_with(
    target: &Arc<Target>,
    source: &MessageSource,
    spec: &TaskSpec,
    request_id: &str,
    within_right: Right<'_>,
    start: &dyn Fn(&Arc<Target>, &Path, &WorkId),
) -> Result<Admission, HostError> {
    validate(source, spec, request_id)?;
    let content = RequestContent::new(target, source, spec)?;
    let jobs = Arc::new(profile_jobs(target)?);
    // An old receipt stays readable after the configuration, the trust or the
    // model route changed. The locked part decides again.
    let settled = matches!(
        known(
            &open_private(&target.instance_dir())?,
            &jobs,
            &content,
            request_id
        )?,
        Known::Conflict | Known::Settled(..)
    );
    let call = Call {
        target,
        jobs: &jobs,
        source,
        spec,
        request_id,
        prepared: if settled {
            None
        } else {
            Some(job::Prepared::new(target, &content, spec, request_id)?)
        },
        content,
    };
    let mut outcome = None;
    within_right(&mut || {
        outcome = Some(target.with_current_work_directory_at_live_epoch(
            |directory, _, record, _| call.admit(directory, record),
        )?);
        Ok(())
    })?;
    let (admission, ready) = outcome.ok_or(HostError::Revoked)?;
    if ready && let Admission::Receipt(receipt) = &admission {
        start(target, &spec.workspace, &receipt.work);
    }
    Ok(admission)
}

/// The recorded outcome of one request. Reads only.
///
/// # Errors
/// A revoked device and unreadable records or jobs. An unreadable state is
/// never reported as a missing request.
pub(crate) fn receipt(target: &Target, request_id: &str) -> Result<Option<TaskReceipt>, HostError> {
    if !valid_request_id(request_id) {
        return Err(invalid_request());
    }
    let owner = DetachedOrigin::owner_of(target).map_err(|_| HostError::Revoked)?;
    let jobs = profile_jobs(target)?;
    target.with_current_work_directory(|directory, record| {
        let Some(request) = WorkRequest::read(directory, request_id)? else {
            return Ok(None);
        };
        // A request of another device is not disclosed.
        if !request.content.same_instance(record) || request.content.owner != owner {
            return Ok(None);
        }
        let job = find(&jobs, &request.work)?;
        Ok(Some(TaskReceipt::new(
            request_id,
            &request,
            job.as_ref(),
            true,
        )))
    })
}

/// Start unfinished message work of this device again after a host restart.
/// Only a job which was admitted and never claimed can start here.
pub(crate) fn recover(target: &Arc<Target>) {
    let target = Arc::clone(target);
    if let Err(error) = std::thread::Builder::new()
        .name("harw-message-work-recovery".to_owned())
        .spawn(move || match unfinished(&target) {
            Ok(open) => recover_workspaces(&target, open),
            Err(_) => tracing::warn!("message_work.recovery_unreadable"),
        })
    {
        tracing::warn!(error = ?error.kind(), "message_work.recovery_not_started");
    }
}

fn recover_workspaces(target: &Target, open: BTreeMap<PathBuf, HashSet<WorkId>>) {
    for (workspace, works) in open {
        let spec = runtime_spec(
            EntryKind::Tui,
            target.home(),
            &workspace,
            local_principal(IngressSurface::Tui),
        );
        let recovered = recover_personal_ready(
            target.home(),
            target.profile_name(),
            &workspace,
            |id, bytes| {
                works.contains(id)
                    && serde_json::from_slice::<DetachedOrigin>(bytes)
                        .is_ok_and(|origin| origin.message_link_current(&spec, target, id))
            },
        );
        if recovered.is_err() {
            tracing::warn!("message_work.recovery_failed");
        }
    }
}

/// Unfinished jobs of recorded requests by workspace. This also completes the
/// marker of a job whose admission was interrupted right after it.
pub(crate) fn unfinished(target: &Target) -> Result<BTreeMap<PathBuf, HashSet<WorkId>>, HostError> {
    let jobs = profile_jobs(target)?;
    target.with_current_work_directory(|directory, record| {
        record.require_active()?;
        let listed = WorkRequest::list(directory, record, MAX_RECOVERED)?;
        let mut open = BTreeMap::<PathBuf, HashSet<WorkId>>::new();
        let mut unread = listed.damaged || listed.truncated;
        for request in listed.requests {
            match find(&jobs, &request.work) {
                Ok(Some(job)) => {
                    mark(directory, &request);
                    if !is_terminal(job.job.state) {
                        open.entry(PathBuf::from(&request.content.workspace))
                            .or_default()
                            .insert(request.work);
                    }
                }
                Ok(None) => {}
                Err(_) => unread = true,
            }
        }
        if unread {
            tracing::warn!("message_work.recovery_incomplete");
        }
        Ok(open)
    })
}

/// One admission with everything that had to be read before the locks.
struct Call<'a> {
    target: &'a Target,
    jobs: &'a Arc<JobStore>,
    source: &'a MessageSource,
    spec: &'a TaskSpec,
    request_id: &'a str,
    content: RequestContent,
    prepared: Option<job::Prepared>,
}

impl Call<'_> {
    /// The decision and every write, under the caller's right and the locks of
    /// the target. The flag tells whether the job still waits for its start.
    fn admit(
        &self,
        directory: &File,
        record: &PersonalUiaRecord,
    ) -> Result<(Admission, bool), HostError> {
        record.require_active()?;
        let prior = match known(directory, self.jobs, &self.content, self.request_id)? {
            Known::New => None,
            Known::Open(request) => Some(request),
            Known::Conflict => return Ok((Admission::Conflict, false)),
            Known::Settled(request, job) => {
                if job.is_some() {
                    mark(directory, &request);
                }
                return Ok(self.receipt(&request, job.as_ref(), true));
            }
        };
        self.target.require_new_work()?;
        // The request was still settled before the locks and is not any more.
        let prepared = self
            .prepared
            .as_ref()
            .ok_or_else(|| HostError::Busy("The work request changed. Try again.".into()))?;
        if prior
            .as_ref()
            .is_some_and(|request| request.workspace != prepared.workspace())
        {
            return Ok((Admission::Conflict, false));
        }
        match source::verify(self.target, directory, record, self.source) {
            // A proposal of a wake belongs to no message. Its stored decision
            // proves it.
            Err(HostError::NotFound)
                if self.source.thread.is_none()
                    && self.target.wake_proposed(
                        directory,
                        record,
                        &self.source.message,
                        self.source.digest,
                        &self.spec.objective,
                    )? => {}
            result => result?,
        }

        let proposal = prepared.propose(self.jobs, &self.spec.objective)?;
        let replay = prior.is_some();
        let request = match prior {
            Some(request) if request.work == proposal.work => request,
            Some(_) => {
                return Err(HostError::Storage(
                    "work request does not match its goal".into(),
                ));
            }
            None => {
                let request = WorkRequest::new(
                    self.request_id,
                    self.content.clone(),
                    prepared.workspace(),
                    proposal.work.clone(),
                    Timestamp::now(),
                );
                request.persist(directory)?;
                request
            }
        };
        prepared.approve(self.target, directory, record, &request.work)?;
        let enqueued = prepared.enqueue(proposal);
        match (enqueued, find(self.jobs, &request.work)) {
            (_, Ok(Some(job))) => {
                mark(directory, &request);
                Ok(self.receipt(&request, Some(&job), replay))
            }
            // The job was written but cannot be read back.
            (Ok(()), _) => {
                mark(directory, &request);
                Ok(self.receipt(&request, None, replay))
            }
            (Err(_), Err(_)) => Ok(self.receipt(&request, None, replay)),
            // Proven absent, so the same request may finish it.
            (Err(error), Ok(None)) => Err(error),
        }
    }

    fn receipt(
        &self,
        request: &WorkRequest,
        job: Option<&StoredJob>,
        replay: bool,
    ) -> (Admission, bool) {
        (
            Admission::Receipt(TaskReceipt::new(self.request_id, request, job, replay)),
            job.is_some_and(|job| job.job.state == JobState::Ready),
        )
    }
}

enum Known {
    New,
    Conflict,
    /// Recorded, but interrupted before the job was written.
    Open(WorkRequest),
    /// The job exists, or its marker proves that it once did.
    Settled(WorkRequest, Option<StoredJob>),
}

fn known(
    directory: &File,
    jobs: &JobStore,
    content: &RequestContent,
    request_id: &str,
) -> Result<Known, HostError> {
    let Some(request) = WorkRequest::read(directory, request_id)? else {
        return Ok(Known::New);
    };
    if request.content != *content {
        return Ok(Known::Conflict);
    }
    Ok(match find(jobs, &request.work)? {
        Some(job) => Known::Settled(request, Some(job)),
        None if request.is_admitted(directory)? => Known::Settled(request, None),
        None => Known::Open(request),
    })
}

/// `None` only if the ledger proves that there is no such job.
fn find(jobs: &JobStore, work: &WorkId) -> Result<Option<StoredJob>, HostError> {
    match jobs.get(work) {
        Ok(job) => Ok(Some(job)),
        Err(SessionStoreError::JobNotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The job is the proof. A marker which could not be written follows with the
/// next replay or restart.
fn mark(directory: &File, request: &WorkRequest) {
    if request.mark_admitted(directory).is_err() {
        tracing::warn!("message_work.marker_not_written");
    }
}

/// Start the worker on its own thread: the caller may still hold host guards,
/// and the launcher waits for the first moments of the process.
fn start(target: &Arc<Target>, workspace: &Path, work: &WorkId) {
    let (target, workspace, work) = (Arc::clone(target), workspace.to_path_buf(), work.clone());
    if let Err(error) = std::thread::Builder::new()
        .name("harw-message-work-start".to_owned())
        .spawn(move || {
            // The job stays ready, so a replay or a restart starts it.
            if launch(&target, &workspace, &work).is_err() {
                tracing::warn!("message_work.start_failed");
            }
        })
    {
        tracing::warn!(error = ?error.kind(), "message_work.start_failed");
    }
}

/// Start the worker of message work again, after the owner released its pause.
/// A worker that still waits for the release keeps the job, and work which no
/// message asked for is left to its own launcher.
///
/// # Errors
/// A revoked device and unreadable records.
pub(crate) fn restart(target: &Arc<Target>, work: &WorkId) -> Result<(), HostError> {
    let request = target.with_current_work_directory(|directory, record| {
        let listed = WorkRequest::list(directory, record, MAX_RECOVERED)?;
        Ok(listed
            .requests
            .into_iter()
            .find(|request| request.work == *work))
    })?;
    if let Some(request) = request {
        start(target, Path::new(&request.content.workspace), work);
    }
    Ok(())
}

fn launch(target: &Target, workspace: &Path, work: &WorkId) -> Result<(), String> {
    let home = target.home();
    let jobs = profile_jobs(target).map_err(|error| error.to_string())?;
    let spec = runtime_spec(
        EntryKind::Tui,
        home,
        workspace,
        local_principal(IngressSurface::Tui),
    );
    if !personal_activity_route(&jobs, workspace, work)
        .and_then(|bytes| serde_json::from_slice::<DetachedOrigin>(&bytes).ok())
        .is_some_and(|origin| origin.message_link_current(&spec, target, work))
    {
        return Err("Personal UIA message work is no longer approved.".into());
    }
    crate::chat::capped_launcher(
        home,
        personal_launcher(home, target.profile_name().to_owned(), workspace),
    )(work, WorkDriverLaunchPhase::Launch)
}

fn profile_jobs(target: &Target) -> Result<JobStore, HostError> {
    let profile = harw_home::profile_dir(target.home(), target.profile_name())
        .map_err(|_| HostError::Storage("active profile is unavailable".into()))?;
    Ok(JobStore::new(&profile))
}

/// The same rule as for a request ID on the wire.
fn valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REQUEST_ID_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate(source: &MessageSource, spec: &TaskSpec, request_id: &str) -> Result<(), HostError> {
    if !valid_request_id(request_id)
        || spec.objective.trim().is_empty()
        || spec.objective.len() > ASSISTANT_WORK_INSTRUCTION_BYTES
        || !is_personal_author_item_id(&source.message)
    {
        return Err(invalid_request());
    }
    if source
        .thread
        .as_deref()
        .is_some_and(|id| named(id).is_none())
    {
        return Err(HostError::Denied(
            "Work cannot be started from this conversation.".into(),
        ));
    }
    if !spec.workspace.is_absolute() {
        return Err(unavailable_workspace());
    }
    Ok(())
}

/// A named conversation outside the projects, which have their own rules.
fn named(id: &str) -> Option<AssistantThreadId> {
    AssistantThreadId::parse(id)
        .ok()
        .filter(|thread| thread.project_part().is_none())
}

fn invalid_request() -> HostError {
    HostError::Protocol("invalid work request".into())
}

fn unavailable_workspace() -> HostError {
    HostError::Denied("The workspace is not available for work of this assistant.".into())
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::personal_author_item_id;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn message() -> TestResult<MessageSource> {
        Ok(MessageSource {
            message: personal_author_item_id(ContentDigest::of(b"message"))?,
            digest: ContentDigest::of(b"text"),
            thread: None,
        })
    }

    fn spec(objective: &str) -> TaskSpec {
        TaskSpec {
            objective: objective.to_owned(),
            workspace: "/fixture".into(),
        }
    }

    #[test]
    fn only_an_owner_message_with_a_bounded_objective_is_a_request() -> TestResult {
        assert!(validate(&message()?, &spec("Compare the offers"), "once_1-a").is_ok());
        let long = "x".repeat(MAX_REQUEST_ID_BYTES + 1);
        for id in ["", "a b", "a/b", "a.b", long.as_str()] {
            assert!(validate(&message()?, &spec("Compare"), id).is_err(), "{id}");
        }
        let long = "x".repeat(ASSISTANT_WORK_INSTRUCTION_BYTES + 1);
        for objective in [" \n", long.as_str()] {
            assert!(validate(&message()?, &spec(objective), "once").is_err());
        }
        let mut other = message()?;
        other.message = ItemId::from_str("assistant-reply");
        assert!(validate(&other, &spec("Compare"), "once").is_err());
        let mut thread = message()?;
        thread.thread = Some("side".into());
        assert!(validate(&thread, &spec("Compare"), "once").is_ok());
        let part = harw_protocol::project_memory::PartId::parse(&"a".repeat(64))?;
        let project = AssistantThreadId::for_project(&part);
        for refused in [project.as_str(), "", "not a thread"] {
            thread.thread = Some(refused.to_owned());
            assert!(
                matches!(
                    validate(&thread, &spec("Compare"), "once"),
                    Err(HostError::Denied(_))
                ),
                "{refused}"
            );
        }
        let mut relative = spec("Compare");
        relative.workspace = "fixture".into();
        assert!(validate(&message()?, &relative, "once").is_err());
        Ok(())
    }
}
