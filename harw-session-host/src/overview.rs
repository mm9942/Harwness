//! Backend of the global `overview` methods (`jobs.*`, `agents.*`): the
//! durable job records of the profile and the agent library.
//!
//! One implementation serves the gateway and the on-device host. It reads and
//! mutates the job store only through the store's own transitions
//! (`JobStore::list|get|cancel|retry`, the same ones `/ps`, `/cancel` and
//! `/retry` use) and applies the tenant rule of `job_tenant`: a caller with a
//! tenant sees only its own jobs, a foreign job answers like an unknown one.
//! Personal and ambiguous launches remain outside the profile overview even
//! for unrestricted callers. The personal activity path owns disclosure.
//! Jobs of projects with their own memory are in ledgers of their own. They
//! appear only in a [`JobsView`] with [`JobLedgers::WithProjects`].
//! The host admits every call first (hello, feature, caps, tenant); nothing
//! here reads rights or tenants from request params.

use std::sync::Arc;

use harw_job_core::{JobDisposition, JobKind, JobOutcome, JobState, StoredJob};
use harw_protocol::agent_tree::{AgentRunKind, AgentTerminal, GraphAgent, MAX_TEXT_CHARS};
use harw_protocol::channel::{JobCursor, JobTable};
use harw_protocol::session_wire::{
    AgentDefinition, CommandEffect, CommandRunResult, JobDetail, JobHistoryEntry, JobLeaseObservation, JobRow,
    JobsListParams, JobsListResult, MAX_OVERVIEW_ROWS,
};
use harw_session_store::{CancelRequest, JobListQuery, JobStore, RetryRequest, SessionStoreError};
use harw_types::{ApprovalActor, ContentDigest, SessionId, TenantId, WorkId};
use jiff::Timestamp;
use tokio::sync::Semaphore;

use crate::driver::LiveAgent;
use crate::error::HostError;

mod events;
mod projects;

pub use projects::{
    JobLedgers, JobsSeen, LedgerId, ProjectJobLedgers, ProjectLedger, ProjectLedgerList,
};

/// Source of the agent library (built-in roster and custom definitions).
pub type AgentLibrary = Arc<dyn Fn() -> Vec<AgentDefinition> + Send + Sync>;

/// Records scanned per call at most (bounds the cost of a listing).
const MAX_SCAN: usize = 2_000;
/// Records scanned per call at most in all project ledgers together.
const MAX_PROJECT_SCAN: usize = 2_000;
/// Project ledgers read per call at most.
const MAX_PROJECT_LEDGERS: usize = 64;
/// Text for a project job whose ledger is closed right now.
const PROJECT_WORK_UNREAD: &str = "the work of this project cannot be read right now";
/// Replaces a store error that would show the directory of a project part.
const DETAILS_WITHHELD: &str = "details withheld for an isolated project";
/// Page size of the store listing.
const PAGE: usize = 200;
/// Bound of one `key: value` line of the spec summary (chars).
const SPEC_VALUE_CHARS: usize = 240;
/// Bound of the spec summary lines.
const SPEC_MAX_LINES: usize = 24;
/// Bound of the output tail (chars).
const OUTPUT_TAIL_CHARS: usize = 2_000;
/// Keys of the job input that never appear in the summary.
const SECRET_HINTS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "auth",
    "credential",
    "env",
    "key",
];
/// Input keys tried (in order) for the row title.
const TITLE_KEYS: &[&str] = &[
    "title", "name", "task", "goal", "summary", "prompt", "command",
];
/// Input keys tried (in order) for the session link.
const SESSION_KEYS: &[&str] = &[
    "session_id",
    "parent_session",
    "parent_session_id",
    "owner_session",
];

/// Input kind and job kind of a durable child agent.
const AGENT_JOB_KIND: &str = "agent";
/// Input key of a durable child agent: the chat its tree belongs to.
const ROOT_SESSION_KEY: &str = "root_session_id";
/// Ledger reads for agent graphs at the same time.
static GRAPH_READS: Semaphore = Semaphore::const_new(4);

/// The jobs of one chat.
pub(crate) struct SessionJobs {
    /// Active jobs first, then newest first.
    pub jobs: Vec<SessionJob>,
    /// The chat may have more jobs.
    pub truncated: bool,
}

/// One job of a chat.
pub(crate) struct SessionJob {
    pub row: JobRow,
    /// The child agent this job runs, if it runs one.
    pub agent: Option<JobAgent>,
}

/// What a job record says about the child agent it runs.
pub(crate) struct JobAgent {
    pub child: String,
    pub parent: Option<String>,
    pub role: Option<String>,
    pub task: Option<String>,
}

/// The global jobs and agents backend.
pub struct Overview {
    jobs: Option<Arc<JobStore>>,
    library: Option<AgentLibrary>,
    /// `None`: this host knows no projects with their own memory.
    projects: Option<Arc<dyn ProjectJobLedgers>>,
}

impl std::fmt::Debug for Overview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overview")
            .field("jobs", &self.jobs.is_some())
            .field("library", &self.library.is_some())
            .field("projects", &self.projects.is_some())
            .finish()
    }
}

impl Overview {
    /// Backend over `jobs` (`None`: no job store, listings are empty) and an
    /// optional agent library.
    #[must_use]
    pub fn new(jobs: Option<Arc<JobStore>>, library: Option<AgentLibrary>) -> Self {
        Self {
            jobs,
            library,
            projects: None,
        }
    }

    /// Also makes the jobs of projects with their own memory available, but only
    /// to a [`JobLedgers::WithProjects`] view.
    #[must_use]
    pub fn with_project_jobs(mut self, source: Arc<dyn ProjectJobLedgers>) -> Self {
        self.projects = Some(source);
        self
    }

    /// The jobs in `ledgers`. The host has checked that the caller may use them.
    #[must_use]
    pub fn jobs_view(&self, ledgers: JobLedgers) -> JobsView<'_> {
        JobsView {
            overview: self,
            projects: match ledgers {
                JobLedgers::Profile => None,
                JobLedgers::WithProjects => self.projects.as_deref(),
            },
        }
    }

    /// The agent library rows; empty without a source.
    #[must_use]
    pub fn library(&self) -> Vec<AgentDefinition> {
        self.library
            .as_ref()
            .map(|library| library())
            .unwrap_or_default()
    }

    /// `jobs.list`: the visible jobs, newest first, filtered by state.
    ///
    /// # Errors
    /// [`HostError::Storage`] when the store cannot be read.
    pub fn jobs_list(
        &self,
        tenant: Option<&TenantId>,
        params: &JobsListParams,
    ) -> Result<JobsListResult, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .jobs_list(tenant, params)
            .map(|seen| seen.answer)
    }

    /// `jobs.table.v1`: as [`Self::jobs_list`], each row with its cursor for
    /// `audience`.
    ///
    /// # Errors
    /// [`HostError::Storage`] when the store cannot be read.
    pub fn job_table(
        &self,
        tenant: Option<&TenantId>,
        params: &JobsListParams,
        audience: ContentDigest,
    ) -> Result<JobTable, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .job_table(tenant, params, audience)
            .map(|seen| seen.answer)
    }

    /// The visible jobs of one chat, for its agent graph. `None` without a job
    /// store. A record that does not name its chat is left out.
    ///
    /// # Errors
    /// [`HostError::Storage`] when the store cannot be read.
    pub(crate) async fn session_jobs(
        self: &Arc<Self>,
        tenant: Option<TenantId>,
        session: SessionId,
    ) -> Result<Option<SessionJobs>, HostError> {
        if self.jobs.is_none() {
            return Ok(None);
        }
        let unavailable = || HostError::Storage("job ledger unavailable".into());
        let permit = GRAPH_READS.acquire().await.map_err(|_| unavailable())?;
        let overview = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            overview.scan_session(tenant.as_ref(), session.as_str())
        })
        .await
        .map_err(|_| unavailable())?
    }

    fn scan_session(
        &self,
        tenant: Option<&TenantId>,
        session: &str,
    ) -> Result<Option<SessionJobs>, HostError> {
        let Some(store) = &self.jobs else {
            return Ok(None);
        };
        let now = Timestamp::now();
        let mut found: Vec<(Timestamp, SessionJob)> = Vec::new();
        let mut cursor = None;
        let mut scanned = 0usize;
        let unread = loop {
            let page = store.list(&JobListQuery {
                states: None,
                holder: None,
                limit: PAGE,
                cursor: cursor.clone(),
            })?;
            scanned += page.jobs.len();
            for record in &page.jobs {
                if !visible(store, tenant, record) || !belongs_to(record, session) {
                    continue;
                }
                let mut row = row_of(record, now);
                row.session_id = Some(session.to_owned());
                row.lease = lease_observation(record, now);
                let agent = agent_of(record, session);
                found.push((record.submitted_at, SessionJob { row, agent }));
            }
            match page.next_cursor {
                Some(next) if scanned < MAX_SCAN && !page.jobs.is_empty() => cursor = Some(next),
                rest => break rest.is_some(),
            }
        };
        found.sort_by(|(at, a), (bt, b)| {
            is_active(&b.row)
                .cmp(&is_active(&a.row))
                .then_with(|| bt.cmp(at))
                .then_with(|| a.row.work_id.cmp(&b.row.work_id))
        });
        let limit = MAX_OVERVIEW_ROWS as usize;
        let truncated = unread || found.len() > limit;
        found.truncate(limit);
        // A claim can move while we paginate. Only release a bounded
        // sample after confirming the same admitted record and fence.
        for (_, job) in &mut found {
            if let Some(sample) = &job.row.lease {
                let fresh = store.get(&WorkId::from_str(&job.row.work_id)).ok()
                    .filter(|r| visible(store, tenant, r) && belongs_to(r, session))
                    .and_then(|r| lease_observation(&r, Timestamp::now()));
                if fresh.as_ref() != Some(sample) {
                    job.row.lease = None;
                    job.row.duration_ms = None;
                }
            }
        }
        Ok(Some(SessionJobs {
            jobs: found.into_iter().map(|(_, job)| job).collect(),
            truncated,
        }))
    }

    /// `jobs.get`: spec summary, status history and output tail of one job.
    ///
    /// # Errors
    /// [`HostError::NotFound`] for an unknown or foreign job.
    pub fn jobs_get(
        &self,
        tenant: Option<&TenantId>,
        work_id: &str,
    ) -> Result<JobDetail, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .jobs_get(tenant, work_id)
    }

    /// `jobs.cancel`: the store's cancel transition (the same one `/cancel`
    /// and `/stop` use). A foreign job answers like an unknown one.
    ///
    /// # Errors
    /// [`HostError::NotFound`] for an unknown or foreign job.
    pub fn jobs_cancel(
        &self,
        tenant: Option<&TenantId>,
        actor: &ApprovalActor,
        work_id: &str,
    ) -> Result<CommandRunResult, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .jobs_cancel(tenant, actor, work_id)
    }

    /// `jobs.retry`: the store's retry transition (the same one `/retry`
    /// uses); respects the retry policy.
    ///
    /// # Errors
    /// [`HostError::NotFound`] for an unknown or foreign job.
    pub fn jobs_retry(
        &self,
        tenant: Option<&TenantId>,
        actor: &ApprovalActor,
        work_id: &str,
    ) -> Result<CommandRunResult, HostError> {
        self.jobs_view(JobLedgers::Profile)
            .jobs_retry(tenant, actor, work_id)
    }

    fn store(&self) -> Result<&Arc<JobStore>, HostError> {
        self.jobs
            .as_ref()
            .ok_or_else(|| HostError::Denied("no job store on this host".into()))
    }
}

/// The jobs of the ledgers one caller may use. Every id it returns or accepts for
/// a project job names the ledger, so an operation reaches only the ledger in
/// which the job was observed.
pub struct JobsView<'a> {
    overview: &'a Overview,
    /// Only with [`JobLedgers::WithProjects`] and an installed source.
    projects: Option<&'a dyn ProjectJobLedgers>,
}

/// One visible job and the ledger it is in; `None` is the profile's.
struct Found {
    ledger: Option<LedgerId>,
    store: Arc<JobStore>,
    record: StoredJob,
}

impl Found {
    fn wire_id(&self) -> WorkId {
        projects::wire_id(self.ledger.as_ref(), &self.record.job.id)
    }

    /// The refusal of the store, without the directory of a project part.
    fn refused(&self, error: &SessionStoreError) -> CommandRunResult {
        let text = error.to_string();
        let part = self
            .store
            .root()
            .parent()
            .and_then(std::path::Path::file_name)
            .and_then(std::ffi::OsStr::to_str);
        if self.ledger.is_some() && part.is_some_and(|part| text.contains(part)) {
            return refused(DETAILS_WITHHELD);
        }
        refused(&text)
    }
}

/// A listed row with its sort key.
type Listed = (Timestamp, JobRow, JobCursor);

/// What a listing found in the project ledgers.
#[derive(Default)]
struct ProjectRows {
    rows: Vec<Listed>,
    /// A ledger has more records than were read.
    more: bool,
    /// Work of at least one project could not be read.
    unread: bool,
}

impl<'a> JobsView<'a> {
    /// As [`Overview::jobs_list`].
    ///
    /// # Errors
    /// [`HostError::Storage`] when the profile's store cannot be read.
    pub fn jobs_list(
        &self,
        tenant: Option<&TenantId>,
        params: &JobsListParams,
    ) -> Result<JobsSeen<JobsListResult>, HostError> {
        let seen = self.job_table(tenant, params, ContentDigest::of(b"local overview"))?;
        Ok(JobsSeen {
            answer: seen.answer.snapshot,
            projects_unread: seen.projects_unread,
        })
    }

    /// As [`Overview::job_table`]. A project ledger that cannot be read never
    /// fails the table; [`JobsSeen::projects_unread`] reports it.
    ///
    /// # Errors
    /// [`HostError::Storage`] when the profile's store cannot be read.
    pub fn job_table(
        &self,
        tenant: Option<&TenantId>,
        params: &JobsListParams,
        audience: ContentDigest,
    ) -> Result<JobsSeen<JobTable>, HostError> {
        let limit = params
            .limit
            .map_or(MAX_OVERVIEW_ROWS, |limit| limit.clamp(1, MAX_OVERVIEW_ROWS))
            as usize;
        let mut rows = match &self.overview.jobs {
            Some(store) => read_ledger(store, None, tenant, &params.states, audience, MAX_SCAN)?.0,
            None => Vec::new(),
        };
        let projects = self
            .projects
            .map(|source| read_projects(source, tenant, &params.states, audience));
        let projects_unread = projects.as_ref().map(|projects| projects.unread);
        let projects = projects.unwrap_or_default();
        rows.extend(projects.rows);
        rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.work_id.cmp(&b.1.work_id)));
        let truncated = projects.more || rows.len() > limit;
        rows.truncate(limit);
        let (jobs, cursors) = rows
            .into_iter()
            .map(|(_, row, cursor)| (row, cursor))
            .unzip();
        Ok(JobsSeen {
            answer: JobTable {
                snapshot: JobsListResult {
                    jobs,
                    truncated,
                    projects_unread,
                },
                cursors,
            },
            projects_unread,
        })
    }

    /// As [`Overview::jobs_get`].
    ///
    /// # Errors
    /// [`HostError::NotFound`] for an unknown or foreign job,
    /// [`HostError::Busy`] when the project of the job cannot be read.
    pub fn jobs_get(
        &self,
        tenant: Option<&TenantId>,
        work_id: &str,
    ) -> Result<JobDetail, HostError> {
        let found = self.find(tenant, work_id)?;
        Ok(events::detail(found.ledger.as_ref(), &found.record))
    }

    /// As [`Overview::jobs_cancel`], in the ledger the id names.
    ///
    /// # Errors
    /// As for [`Self::jobs_get`].
    pub fn jobs_cancel(
        &self,
        tenant: Option<&TenantId>,
        actor: &ApprovalActor,
        work_id: &str,
    ) -> Result<CommandRunResult, HostError> {
        let found = self.find_target(tenant, work_id)?;
        let outcome = found.store.cancel(
            &found.record.job.id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: actor.clone(),
                reason: "abgebrochen über die Übersicht".to_owned(),
            },
        );
        Ok(match outcome {
            Ok(transition) => applied(format!(
                "Job {} abgebrochen (war {:?}, Revision {}).",
                found.wire_id(),
                transition.previous_state,
                transition.revision
            )),
            Err(error) => found.refused(&error),
        })
    }

    /// As [`Overview::jobs_retry`], in the ledger the id names.
    ///
    /// # Errors
    /// As for [`Self::jobs_get`].
    pub fn jobs_retry(
        &self,
        tenant: Option<&TenantId>,
        actor: &ApprovalActor,
        work_id: &str,
    ) -> Result<CommandRunResult, HostError> {
        let found = self.find_target(tenant, work_id)?;
        let outcome = found.store.retry(
            &found.record.job.id,
            &RetryRequest {
                retried_at: Timestamp::now(),
                retried_by: actor.clone(),
            },
        );
        Ok(match outcome {
            Ok(event) => applied(format!(
                "Job {} erneut angefordert (jetzt {:?}, Revision {}).",
                found.wire_id(),
                event.state,
                event.revision
            )),
            Err(error) => found.refused(&error),
        })
    }

    /// Ledger source, ledger and stored id, if this view has projects and
    /// `work_id` names one of their jobs.
    fn project_job<'w>(
        &self,
        work_id: &'w str,
    ) -> Option<(&'a dyn ProjectJobLedgers, LedgerId, &'w str)> {
        let source = self.projects?;
        let (ledger, id) = projects::split(work_id)?;
        Some((source, ledger, id))
    }

    /// As [`Self::find`]. For a job of the profile a missing store is reported
    /// before an invalid id.
    fn find_target(&self, tenant: Option<&TenantId>, work_id: &str) -> Result<Found, HostError> {
        if self.project_job(work_id).is_none() {
            self.overview.store()?;
        }
        self.find(tenant, work_id)
    }

    /// The visible job behind `work_id`. An id that names a project ledger is
    /// looked up there and nowhere else.
    fn find(&self, tenant: Option<&TenantId>, work_id: &str) -> Result<Found, HostError> {
        if let Some((source, ledger, id)) = self.project_job(work_id) {
            return find_in_project(source, ledger, tenant, id);
        }
        check_work_id(work_id)?;
        let store = self.overview.store()?;
        match store.get(&WorkId::from_str(work_id)) {
            Ok(record) if visible(store, tenant, &record) => Ok(Found {
                ledger: None,
                store: Arc::clone(store),
                record,
            }),
            Ok(_)
            | Err(SessionStoreError::JobNotFound { .. } | SessionStoreError::CorruptJob { .. }) => {
                Err(HostError::NotFound)
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn check_work_id(work_id: &str) -> Result<(), HostError> {
    if work_id.is_empty() || work_id.len() > 200 {
        return Err(HostError::Protocol("invalid work_id".into()));
    }
    Ok(())
}

/// Never falls back to another ledger, and never passes on a store error, which
/// can name the directory of the part.
fn find_in_project(
    source: &dyn ProjectJobLedgers,
    ledger: LedgerId,
    tenant: Option<&TenantId>,
    id: &str,
) -> Result<Found, HostError> {
    check_work_id(id)?;
    let store = match source.open(&ledger) {
        ProjectLedger::Open(store) => store,
        ProjectLedger::Unread => return Err(HostError::Busy(PROJECT_WORK_UNREAD.into())),
        ProjectLedger::Empty | ProjectLedger::Unknown => return Err(HostError::NotFound),
    };
    match store.get(&WorkId::from_str(id)) {
        Ok(record) if visible(&store, tenant, &record) => Ok(Found {
            ledger: Some(ledger),
            store,
            record,
        }),
        Ok(_)
        | Err(SessionStoreError::JobNotFound { .. } | SessionStoreError::CorruptJob { .. }) => {
            Err(HostError::NotFound)
        }
        Err(_) => Err(HostError::Busy(PROJECT_WORK_UNREAD.into())),
    }
}

/// The visible jobs of one ledger in `states` (empty: all), and whether it has
/// more than the `budget` records read here.
fn read_ledger(
    store: &JobStore,
    ledger: Option<&LedgerId>,
    tenant: Option<&TenantId>,
    states: &[String],
    audience: ContentDigest,
    budget: usize,
) -> Result<(Vec<Listed>, bool), HostError> {
    let mut rows = Vec::new();
    let mut cursor = None;
    let mut scanned = 0usize;
    loop {
        let page = store.list(&JobListQuery {
            states: None,
            holder: None,
            limit: PAGE.min(budget.saturating_sub(scanned)),
            cursor: cursor.clone(),
        })?;
        scanned += page.jobs.len();
        for record in &page.jobs {
            if !visible(store, tenant, record) {
                continue;
            }
            let row = listed_row(ledger, record, Timestamp::now());
            if states.is_empty() || states.contains(&row.state) {
                rows.push((
                    record.submitted_at,
                    row,
                    events::cursor(ledger, record, audience)?,
                ));
            }
        }
        match page.next_cursor {
            Some(next) if scanned < budget && !page.jobs.is_empty() => cursor = Some(next),
            rest => return Ok((rows, rest.is_some())),
        }
    }
}

/// The visible jobs of the open project ledgers, within one common budget.
fn read_projects(
    source: &dyn ProjectJobLedgers,
    tenant: Option<&TenantId>,
    states: &[String],
    audience: ContentDigest,
) -> ProjectRows {
    let ProjectLedgerList { mut open, unread } = source.list();
    let mut found = ProjectRows {
        unread: unread || open.len() > MAX_PROJECT_LEDGERS,
        ..ProjectRows::default()
    };
    open.truncate(MAX_PROJECT_LEDGERS);
    let budget = (MAX_PROJECT_SCAN / open.len().max(1)).max(1);
    for (ledger, store) in &open {
        let read = read_ledger(store, Some(ledger), tenant, states, audience, budget);
        let Ok((rows, more)) = read else {
            found.unread = true;
            continue;
        };
        // The project may have been locked or deleted while it was read.
        match source.open(ledger) {
            ProjectLedger::Open(_) => {
                found.rows.extend(rows);
                found.more |= more;
            }
            ProjectLedger::Unread => found.unread = true,
            ProjectLedger::Empty | ProjectLedger::Unknown => {}
        }
    }
    found
}

fn visible(store: &JobStore, caller: Option<&TenantId>, record: &StoredJob) -> bool {
    crate::identity::tenant_admits(caller, Some(record.scope.tenant()))
        && matches!(store.is_ordinary_profile_job(record), Ok(true))
}

fn input_text<'a>(record: &'a StoredJob, key: &str) -> Option<&'a str> {
    record.input.get(key).and_then(serde_json::Value::as_str)
}

fn is_agent(record: &StoredJob) -> bool {
    matches!(&record.job.kind, JobKind::Custom(kind) if kind == AGENT_JOB_KIND)
        && input_text(record, "kind") == Some(AGENT_JOB_KIND)
}

/// Whether the record itself names `session` as its chat.
fn belongs_to(record: &StoredJob, session: &str) -> bool {
    let names = |key: &str| input_text(record, key) == Some(session);
    SESSION_KEYS.iter().any(|key| names(key)) || (is_agent(record) && names(ROOT_SESSION_KEY))
}

/// The child agent a job of the chat `session` runs. Role and parent come only
/// from a recovery snapshot of the same child.
fn agent_of(record: &StoredJob, session: &str) -> Option<JobAgent> {
    if !is_agent(record) || input_text(record, ROOT_SESSION_KEY) != Some(session) {
        return None;
    }
    let child = input_text(record, "child_id").filter(|id| !id.is_empty())?;
    let snapshot = record
        .input
        .pointer("/recovery/snapshot")
        .filter(|snapshot| {
            snapshot.get("child").and_then(serde_json::Value::as_str) == Some(child)
        });
    let text =
        |value: Option<&serde_json::Value>| value.and_then(|value| text_of(value, MAX_TEXT_CHARS));
    Some(JobAgent {
        child: child.to_owned(),
        parent: snapshot
            .and_then(|snapshot| snapshot.get("parent"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        role: text(snapshot.and_then(|snapshot| snapshot.get("role"))),
        task: text(record.input.get("task")),
    })
}

fn is_active(row: &JobRow) -> bool {
    matches!(row.state.as_str(), "queued" | "running" | "blocked")
}

/// A reported time in Unix milliseconds; zero means that none is known.
fn known_time(ms: u64) -> Option<Timestamp> {
    i64::try_from(ms)
        .ok()
        .filter(|ms| *ms > 0)
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
}

/// The child agents of one chat: the live ones, joined with the jobs that run
/// them, and those that only an active job still names (for example after a
/// restart). `jobs` is `None` when the ledger says nothing about the chat.
pub(crate) fn graph_agents(live: Vec<LiveAgent>, jobs: Option<&SessionJobs>) -> Vec<GraphAgent> {
    let mut backed = Vec::new();
    for job in jobs.iter().flat_map(|jobs| &jobs.jobs) {
        if let Some(agent) = &job.agent {
            backed.push((agent, &job.row));
        }
    }
    let unbacked = if jobs.is_some_and(|jobs| !jobs.truncated) {
        AgentRunKind::Foreground
    } else {
        AgentRunKind::Unknown
    };
    let mut agents: Vec<GraphAgent> = live
        .into_iter()
        .map(|agent| {
            let job = backed.iter().find(|(run, _)| run.child == agent.agent_id);
            let terminal = match agent.state.as_str() {
                "done" => Some(AgentTerminal::Completed),
                // The driver reports a stopped agent as failed, too, so no
                // reason is claimed.
                "failed" => Some(AgentTerminal::Failed(String::new())),
                _ => None,
            };
            GraphAgent {
                parent: agent.parent,
                role: agent.role,
                kind: job.map_or(unbacked, |_| AgentRunKind::Durable),
                own_turn_active: agent.state == "running",
                terminal,
                task: job.and_then(|(run, _)| run.task.clone()),
                started_at: known_time(agent.started_ms),
                job_work_id: job.map(|(_, row)| row.work_id.clone()),
                last_milestone: agent.current_tool,
                tokens: agent.tokens,
                tool_calls: Some(agent.tool_calls),
                model: agent.model,
                id: agent.agent_id,
            }
        })
        .collect();
    for (run, row) in backed {
        if !is_active(row) || agents.iter().any(|agent| agent.id == run.child) {
            continue;
        }
        agents.push(GraphAgent {
            id: run.child.clone(),
            parent: run.parent.clone(),
            role: run
                .role
                .clone()
                .unwrap_or_else(|| AGENT_JOB_KIND.to_owned()),
            kind: AgentRunKind::Durable,
            own_turn_active: row.state == "running",
            terminal: None,
            task: run.task.clone(),
            started_at: row.started_ms.and_then(known_time),
            job_work_id: Some(row.work_id.clone()),
            last_milestone: None,
            tokens: None,
            tool_calls: None,
            model: None,
        });
    }
    agents
}

fn applied(text: String) -> CommandRunResult {
    CommandRunResult {
        ok: true,
        text,
        data: None,
        effect: CommandEffect::Applied,
        reason_code: None,
        stepup: None,
    }
}

fn refused(text: &str) -> CommandRunResult {
    CommandRunResult {
        ok: false,
        text: text.chars().take(300).collect(),
        data: None,
        effect: CommandEffect::Refused,
        reason_code: Some(harw_protocol::session_wire::refusal_codes::OP_FAILED.to_owned()),
        stepup: None,
    }
}

fn millis(at: Timestamp) -> u64 {
    u64::try_from(at.as_millisecond()).unwrap_or(0)
}

/// Stable state code of a record.
fn state_code(record: &StoredJob) -> &'static str {
    match record.disposition() {
        JobDisposition::Succeeded => "succeeded",
        JobDisposition::Failed => "failed",
        JobDisposition::TimedOut => "timed_out",
        JobDisposition::Cancelled => "cancelled",
        JobDisposition::Blocked => "blocked",
        JobDisposition::Active => match record.job.state {
            JobState::Running => "running",
            _ => "queued",
        },
    }
}

fn kind_label(kind: &JobKind) -> String {
    match kind {
        JobKind::Dream => "dream".to_owned(),
        JobKind::Worker => "worker".to_owned(),
        JobKind::Custom(name) => name.clone(),
    }
}

fn first_line(text: &str, max: usize) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(max)
        .collect()
}

fn text_of(value: &serde_json::Value, max: usize) -> Option<String> {
    let text = match value {
        serde_json::Value::String(text) => first_line(text, max),
        serde_json::Value::Null => return None,
        other => first_line(&other.to_string(), max),
    };
    (!text.trim().is_empty()).then_some(text)
}

fn reason_of(record: &StoredJob) -> Option<String> {
    record
        .completion
        .as_ref()
        .and_then(|completion| match &completion.outcome {
            JobOutcome::Failed { reason }
            | JobOutcome::Cancelled { reason }
            | JobOutcome::Blocked { reason } => Some(first_line(reason, 160)),
            JobOutcome::Succeeded { result } => text_of(result, 160),
        })
        .or_else(|| {
            record
                .cancellation
                .as_ref()
                .map(|cancellation| first_line(&cancellation.reason, 160))
        })
        .filter(|text| !text.is_empty())
}

/// An expired claim remains in history until the store reconciles it.
/// Only a live lease supports displaying a current holder and elapsed time.
fn active_lease(record: &StoredJob, now: Timestamp) -> Option<&harw_job_core::Lease> {
    record.lease.as_ref().filter(|lease| {
        record.job.state == JobState::Running
            && record.completion.is_none()
            && record.cancellation.is_none()
            && lease.work_id == record.job.id
            && lease.epoch == record.lease_epoch
            && lease.epoch > 0
            && !lease.nonce.trim().is_empty()
            && lease.acquired_at <= lease.heartbeat_at
            && lease.heartbeat_at <= now
            && !lease.is_expired(now)
    })
}

/// Only attach after tenant, visibility and session membership checks.
fn lease_observation(record: &StoredJob, now: Timestamp) -> Option<JobLeaseObservation> {
    let lease = active_lease(record, now)?;
    let claim = JobLeaseObservation {
        work_id: record.job.id.to_string(),
        worker_id: lease.holder.clone(),
        record_revision: record.revision,
        lease_epoch: lease.epoch,
        job_attempt: record.job.attempts.checked_add(1)?,
        heartbeat_ms: u64::try_from(lease.heartbeat_at.as_millisecond()).ok()?,
        expires_ms: u64::try_from(lease.expires_at.as_millisecond()).ok()?,
    };
    let checked = u64::try_from(now.as_millisecond()).ok()?;
    claim.current_at(
        record.job.id.as_str(), record.job.attempts,
        u64::try_from(lease.acquired_at.as_millisecond()).ok()?, checked, checked,
    ).then_some(claim)
}

/// One list row of a record.
fn row_of(record: &StoredJob, now: Timestamp) -> JobRow {
    let kind = kind_label(&record.job.kind);
    let title = TITLE_KEYS
        .iter()
        .find_map(|key| record.input.get(*key).and_then(|value| text_of(value, 100)))
        .unwrap_or_else(|| kind.clone());
    let session_id = SESSION_KEYS.iter().find_map(|key| {
        record
            .input
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    });
    let started = record.lease.as_ref().map(|lease| lease.acquired_at);
    let finished = record
        .completion
        .as_ref()
        .map(|completion| completion.completed_at)
        .or_else(|| {
            record
                .cancellation
                .as_ref()
                .map(|cancellation| cancellation.cancelled_at)
        });
    let started_ms = started.map(millis);
    let finished_ms = finished.map(millis);
    let duration_ms = started_ms.and_then(|start| {
        let end = finished_ms.or_else(|| active_lease(record, now).map(|_| millis(now)))?;
        end.checked_sub(start)
    });
    let state = record.job.state;
    JobRow {
        work_id: record.job.id.to_string(),
        kind,
        state: state_code(record).to_owned(),
        title,
        summary: reason_of(record),
        session_id,
        submitted_ms: millis(record.submitted_at),
        started_ms,
        finished_ms,
        duration_ms,
        attempts: record.job.attempts,
        lease: None,
        can_cancel: matches!(
            state,
            JobState::Pending | JobState::Ready | JobState::Running
        ),
        can_retry: matches!(state, JobState::Failed | JobState::Cancelled)
            && record.job.attempts < record.job.retry.max_attempts,
    }
}

/// The row of a record under the id clients see.
fn listed_row(ledger: Option<&LedgerId>, record: &StoredJob, now: Timestamp) -> JobRow {
    JobRow {
        work_id: projects::wire_id(ledger, &record.job.id).to_string(),
        ..row_of(record, now)
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_HINTS.iter().any(|hint| lower.contains(hint))
}

/// Bounded `key: value` lines of the job input; secret-looking keys left out.
fn spec_summary(input: &serde_json::Value) -> String {
    let Some(map) = input.as_object() else {
        return text_of(input, SPEC_VALUE_CHARS).unwrap_or_default();
    };
    let mut lines = Vec::new();
    for (key, value) in map {
        if is_secret_key(key) {
            continue;
        }
        let Some(text) = text_of(value, SPEC_VALUE_CHARS) else {
            continue;
        };
        lines.push(format!("{key}: {text}"));
        if lines.len() >= SPEC_MAX_LINES {
            break;
        }
    }
    lines.join("\n")
}

fn history_of(record: &StoredJob) -> Vec<JobHistoryEntry> {
    let mut history = vec![JobHistoryEntry {
        at_ms: millis(record.submitted_at),
        event: "submitted".to_owned(),
        detail: Some(format!(
            "{} · Versuche {}",
            kind_label(&record.job.kind),
            record.job.attempts
        )),
    }];
    if let Some(lease) = &record.lease {
        history.push(JobHistoryEntry {
            at_ms: millis(lease.acquired_at),
            event: "claimed".to_owned(),
            detail: Some(lease.holder.clone()),
        });
        if lease.heartbeat_at != lease.acquired_at {
            history.push(JobHistoryEntry {
                at_ms: millis(lease.heartbeat_at),
                event: "heartbeat".to_owned(),
                detail: None,
            });
        }
    }
    if let Some(cancellation) = &record.cancellation {
        history.push(JobHistoryEntry {
            at_ms: millis(cancellation.cancelled_at),
            event: "cancelled".to_owned(),
            detail: Some(first_line(&cancellation.reason, 160)),
        });
    }
    if let Some(completion) = &record.completion {
        let (event, detail) = match &completion.outcome {
            JobOutcome::Succeeded { .. } => ("succeeded", None),
            JobOutcome::Failed { reason } => ("failed", Some(first_line(reason, 160))),
            JobOutcome::Cancelled { reason } => ("cancelled", Some(first_line(reason, 160))),
            JobOutcome::Blocked { reason } => ("blocked", Some(first_line(reason, 160))),
        };
        if !(event == "cancelled" && record.cancellation.is_some()) {
            history.push(JobHistoryEntry {
                at_ms: millis(completion.completed_at),
                event: event.to_owned(),
                detail,
            });
        }
    }
    history.sort_by_key(|entry| entry.at_ms);
    history
}

/// Tail of the stored result or reason.
fn output_tail(record: &StoredJob) -> Option<String> {
    let text = match &record.completion.as_ref()?.outcome {
        JobOutcome::Succeeded { result } => match result {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Null => return None,
            other => serde_json::to_string_pretty(other).ok()?,
        },
        JobOutcome::Failed { reason }
        | JobOutcome::Cancelled { reason }
        | JobOutcome::Blocked { reason } => reason.clone(),
    };
    let count = text.chars().count();
    if count <= OUTPUT_TAIL_CHARS {
        return Some(text);
    }
    let tail: String = text.chars().skip(count - OUTPUT_TAIL_CHARS).collect();
    Some(format!("…{tail}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use harw_job_core::{Budget, Job, JobScope, RetryPolicy};
    use harw_session_store::ClaimRequest;
    use harw_types::WorkspaceId;
    use jiff::SignedDuration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    pub(crate) fn fixture_job(
        tenant: &TenantId,
        id: &str,
        kind: JobKind,
        input: serde_json::Value,
    ) -> TestResult<StoredJob> {
        let now = Timestamp::UNIX_EPOCH;
        let ttl = SignedDuration::from_secs(2);
        let mut job = Job::new(
            WorkId::from_str(id),
            kind,
            Budget::unbounded(),
            RetryPolicy::try_new(1, ttl, 2.0, ttl)?,
            now,
        );
        job.mark_ready(now)?;
        Ok(StoredJob {
            job,
            scope: JobScope::new(
                tenant.clone(),
                WorkspaceId::from_str("fixture"),
                ApprovalActor::Operator {
                    id: "fixture".into(),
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
        })
    }

    #[test]
    fn private_and_inconsistent_jobs_are_absent_before_projection_or_control() -> TestResult {
        use harw_session_store::CompleteRequest;
        use harw_session_store::job_store::{WORK_DRIVER_LAUNCHES, WORK_DRIVER_PERSONAL_ROUTES};
        use serde_json::json;

        let root = tempfile::tempdir()?;
        let store = Arc::new(JobStore::new(root.path()));
        let tenant = TenantId::from_str("fixture");
        let actor = ApprovalActor::Operator { id: "owner".into() };
        let overview = Overview::new(Some(Arc::clone(&store)), None);
        let bindings = store.root().join(WORK_DRIVER_LAUNCHES);
        std::fs::create_dir_all(bindings.join("unreadable.json"))?;
        let profile = [9_u8; 32];
        let route = b"private fixture route";
        let mut private = [7_u8; 64];
        private[32..].copy_from_slice(ContentDigest::of(route).as_bytes());
        let routes = store.root().join(WORK_DRIVER_PERSONAL_ROUTES);
        std::fs::create_dir_all(&routes)?;
        std::fs::write(routes.join("private.json"), route)?;
        std::fs::write(bindings.join("profile.json"), profile)?;
        std::fs::write(bindings.join("private.json"), private)?;
        std::fs::write(bindings.join("no-route.json"), private)?;
        let pinned = |bytes: &[u8]| json!({"admitted_launch_digest": ContentDigest::of(bytes)});
        for (id, kind, input) in [
            ("profile", "work_driver", pinned(&profile)),
            ("direct", "work_driver", json!({})),
            ("trigger-ordinary", "intent_cycle", json!({})),
            ("private", "work_driver", pinned(&private)),
            ("no-route", "work_driver", pinned(&private)),
            ("unreadable", "work_driver", json!({})),
            (
                "malformed",
                "work_driver",
                json!({"admitted_launch_digest": null}),
            ),
            ("missing", "work_driver", pinned(&profile)),
            ("invalid", "intent_cycle", json!(null)),
            (
                "trigger-null",
                "intent_cycle",
                json!({"personal_execution": null}),
            ),
        ] {
            store.admit(&fixture_job(
                &tenant,
                id,
                JobKind::Custom(kind.into()),
                input,
            )?)?;
        }
        let id = WorkId::from_str("private");
        let now = Timestamp::now();
        let request = ClaimRequest {
            worker_id: "private-holder".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now,
        };
        let missing = WorkId::from_str("no-route");
        assert!(matches!(
            store.claim(&missing, &request),
            Err(harw_session_store::SessionStoreError::JobApprovalMismatch { work_id })
                if work_id == missing
        ));
        let claim = store.claim(&id, &request)?;
        store.complete(
            &id,
            &CompleteRequest {
                token: claim.token,
                completed_at: now,
                outcome: JobOutcome::Succeeded {
                    result: json!("private result"),
                },
            },
        )?;

        for caller in [Some(&tenant), None] {
            let params = JobsListParams {
                limit: Some(3),
                ..Default::default()
            };
            let list = overview.jobs_list(caller, &params)?;
            assert!(!list.truncated);
            assert_eq!(
                list.jobs
                    .iter()
                    .map(|row| row.work_id.as_str())
                    .collect::<Vec<_>>(),
                ["direct", "profile", "trigger-ordinary"]
            );
            assert_eq!(
                overview.jobs_get(caller, "profile")?.job.kind,
                "work_driver"
            );
            for hidden in [
                "private",
                "no-route",
                "unreadable",
                "malformed",
                "missing",
                "invalid",
                "trigger-null",
            ] {
                let id = WorkId::from_str(hidden);
                let before = store.get(&id)?;
                assert!(matches!(
                    overview.jobs_get(caller, hidden),
                    Err(HostError::NotFound)
                ));
                assert!(matches!(
                    overview.jobs_cancel(caller, &actor, hidden),
                    Err(HostError::NotFound)
                ));
                assert!(matches!(
                    overview.jobs_retry(caller, &actor, hidden),
                    Err(HostError::NotFound)
                ));
                assert!(store.get(&id)? == before);
            }
        }
        Ok(())
    }

    #[test]
    fn expired_claim_is_history_without_a_live_holder_or_running_duration() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = Arc::new(JobStore::new(root.path()));
        let id = WorkId::from_str("expired-view");
        let tenant = TenantId::from_str("fixture");
        let now = Timestamp::UNIX_EPOCH;
        let ttl = SignedDuration::from_secs(2);
        store.admit(&fixture_job(
            &tenant,
            id.as_str(),
            JobKind::Worker,
            serde_json::json!({}),
        )?)?;
        let claim = store.claim(
            &id,
            &ClaimRequest {
                worker_id: "reader".into(),
                lease_ttl: ttl,
                now,
            },
        )?;
        let before = store.get(&id)?;
        let live = now.checked_add(SignedDuration::from_secs(1))?;
        assert_eq!(row_of(&before, live).duration_ms, Some(1_000));
        assert_eq!(
            active_lease(&before, live).map(|lease| lease.holder.as_str()),
            Some("reader")
        );
        assert_eq!(row_of(&before, claim.lease.expires_at).duration_ms, None);
        let sample = lease_observation(&before, live);
        assert!(sample.as_ref().is_some_and(|s| s.worker_id == "reader"
            && s.job_attempt == 1 && s.record_revision == before.revision
            && s.lease_epoch == claim.lease.epoch));
        assert!(row_of(&before, live).lease.is_none());
        assert!(lease_observation(&before, claim.lease.expires_at).is_none());
        let mut bad = before.clone();
        bad.lease_epoch += 1;
        assert!(lease_observation(&bad, live).is_none());
        bad = before.clone();
        if let Some(lease) = bad.lease.as_mut() {
            lease.heartbeat_at = claim.lease.expires_at;
        }
        assert!(lease_observation(&bad, live).is_none());
        bad = before.clone();
        if let Some(lease) = bad.lease.as_mut() {
            lease.holder = "bad\nworker".into();
        }
        assert!(lease_observation(&bad, live).is_none());

        let overview = Overview::new(Some(Arc::clone(&store)), None);
        let list = overview.jobs_list(Some(&tenant), &JobsListParams::default())?;
        let detail = overview.jobs_get(Some(&tenant), id.as_str())?;
        assert_eq!(list.jobs, vec![detail.job.clone()]);
        assert_eq!(detail.job.state, "running");
        assert_eq!(detail.job.started_ms, Some(0));
        assert_eq!(detail.job.finished_ms, None);
        assert_eq!(detail.job.duration_ms, None);
        assert_eq!(detail.holder, None);
        assert!(detail.history.iter().any(|entry| entry.event == "claimed"));
        assert!(store.get(&id)? == before);
        Ok(())
    }

    /// Input of a durable child agent as the runtime stores it.
    fn child_input(root: Option<&str>, child: &str, parent: &str) -> serde_json::Value {
        let mut input = serde_json::json!({
            "kind": "agent",
            "child_id": child,
            "task": "Write tests\nprivate second line",
            "recovery": {"snapshot": {"child": child, "parent": parent, "role": "coder"}},
        });
        if let Some(root) = root {
            input["root_session_id"] = root.into();
        }
        input
    }

    fn agent_kind() -> JobKind {
        JobKind::Custom("agent".into())
    }

    #[tokio::test]
    async fn a_chat_gets_exactly_the_jobs_that_name_it() -> TestResult {
        use serde_json::json;

        let root = tempfile::tempdir()?;
        let store = Arc::new(JobStore::new(root.path()));
        let tenant = TenantId::from_str("fixture");
        let other = TenantId::from_str("other");
        for (tenant, id, kind, input) in [
            (
                &tenant,
                "child",
                agent_kind(),
                child_input(Some("chat"), "c1", "chat"),
            ),
            (
                &tenant,
                "named",
                JobKind::Worker,
                json!({"session_id": "chat"}),
            ),
            (
                &tenant,
                "elsewhere",
                agent_kind(),
                child_input(Some("chat-2"), "c2", "chat"),
            ),
            (
                &tenant,
                "old",
                agent_kind(),
                child_input(None, "c3", "chat"),
            ),
            (
                &tenant,
                "claims",
                JobKind::Worker,
                json!({"root_session_id": "chat"}),
            ),
            (
                &other,
                "foreign",
                agent_kind(),
                child_input(Some("chat"), "c4", "chat"),
            ),
            (
                &tenant,
                "personal",
                JobKind::Custom("intent_cycle".into()),
                json!({"session_id": "chat", "personal_execution": null}),
            ),
        ] {
            store.admit(&fixture_job(tenant, id, kind, input)?)?;
        }
        for work in ["child", "foreign"] {
            store.claim(&WorkId::from_str(work), &ClaimRequest {
                worker_id: format!("executor-{work}"),
                now: Timestamp::now(),
                lease_ttl: SignedDuration::from_secs(60),
            })?;
        }
        let overview = Arc::new(Overview::new(Some(Arc::clone(&store)), None));
        let listed = overview.jobs_list(Some(&tenant), &JobsListParams::default())?;
        let found = overview
            .session_jobs(Some(tenant.clone()), SessionId::from_str("chat"))
            .await?
            .ok_or("missing ledger")?;
        assert!(!found.truncated);
        let ids: Vec<&str> = found
            .jobs
            .iter()
            .map(|job| job.row.work_id.as_str())
            .collect();
        assert_eq!(ids, ["child", "named"]);
        assert!(
            found
                .jobs
                .iter()
                .all(|job| job.row.session_id.as_deref() == Some("chat"))
        );
        let agent = found.jobs[0].agent.as_ref().ok_or("missing agent")?;
        assert_eq!(agent.child, "c1");
        assert_eq!(found.jobs[0].row.lease.as_ref().map(|l| l.worker_id.as_str()),
            Some("executor-child"));
        assert!(listed.jobs.iter().all(|row| row.lease.is_none()));
        assert_eq!(agent.parent.as_deref(), Some("chat"));
        assert_eq!(agent.role.as_deref(), Some("coder"));
        assert_eq!(agent.task.as_deref(), Some("Write tests"));
        assert!(found.jobs[1].agent.is_none());

        // The list of all jobs still does not link a child agent to its chat.
        let mut again = overview.jobs_list(Some(&tenant), &JobsListParams::default())?;
        for (row, old) in again.jobs.iter_mut().zip(&listed.jobs) {
            row.duration_ms = old.duration_ms;
        }
        assert_eq!(again, listed);
        assert!(
            listed
                .jobs
                .iter()
                .any(|row| row.work_id == "child" && row.session_id.is_none())
        );
        let without = Arc::new(Overview::new(None, None));
        assert!(
            without
                .session_jobs(None, SessionId::from_str("chat"))
                .await?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn live_agents_join_their_jobs_and_unknown_jobs_stay_unknown() -> TestResult {
        let tenant = TenantId::from_str("fixture");
        let job = |id: &str, child: &str| -> TestResult<SessionJob> {
            let input = child_input(Some("chat"), child, "chat");
            let record = fixture_job(&tenant, id, agent_kind(), input)?;
            Ok(SessionJob {
                row: row_of(&record, Timestamp::UNIX_EPOCH),
                agent: agent_of(&record, "chat"),
            })
        };
        let live = |id: &str, state: &str| LiveAgent {
            agent_id: id.into(),
            session_id: SessionId::from_str("chat"),
            parent: Some("chat".into()),
            role: "worker".into(),
            model: None,
            state: state.into(),
            current_tool: None,
            started_ms: 0,
            tool_calls: 2,
            tokens: None,
        };
        let mut finished = job("job-finished", "gone")?;
        finished.row.state = "succeeded".into();
        let mut jobs = SessionJobs {
            jobs: vec![job("job-live", "live")?, job("job-lost", "lost")?, finished],
            truncated: false,
        };
        let agents = graph_agents(
            vec![
                live("live", "running"),
                live("plain", "failed"),
                live("new", "paused"),
            ],
            Some(&jobs),
        );
        let shown: Vec<_> = agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent.kind, agent.job_work_id.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("live", AgentRunKind::Durable, Some("job-live")),
                ("plain", AgentRunKind::Foreground, None),
                ("new", AgentRunKind::Foreground, None),
                ("lost", AgentRunKind::Durable, Some("job-lost")),
            ]
        );
        assert!(agents[0].own_turn_active);
        assert_eq!(agents[0].started_at, None);
        assert_eq!(agents[0].task.as_deref(), Some("Write tests"));
        assert_eq!(
            agents[1].terminal,
            Some(AgentTerminal::Failed(String::new()))
        );
        assert!(!agents[2].own_turn_active && agents[2].terminal.is_none());
        // Admitted, but not started: neither active nor counted.
        assert!(!agents[3].own_turn_active);
        assert_eq!(agents[3].tool_calls, None);

        jobs.truncated = true;
        for jobs in [None, Some(&jobs)] {
            let agents = graph_agents(vec![live("plain", "running")], jobs);
            assert_eq!(agents[0].kind, AgentRunKind::Unknown);
        }
        Ok(())
    }
}
