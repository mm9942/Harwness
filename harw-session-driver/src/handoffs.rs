//! Results of child agents that outlive the core that started them.
//!
//! The final row in the job ledger is the durable record of a finished child;
//! the `BackgroundResult` row in the transcript of its parent is the proof
//! that the result was delivered. This module joins the two, so that a chat
//! continues with a result after its core was replaced or the host restarted.
//!
//! It reads rows and cancels waiting ones when a session is stopped. It never
//! submits or restarts a job. While the current spawner knows a child, its
//! mailbox owns the result (see [`crate::children`]).
//!
//! Everything that touches a file runs on a blocking worker. Log lines name
//! neither sessions nor paths: an error text may contain one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use harw_core::child_controller::{CHILD_RETURN_MAX_BYTES, cap_child_return_text};
use harw_core::state_store::CORE_REPLACED_REASON;
use harw_core::{
    BackgroundChildren, BackgroundStatus, ChildComms, ManagedAgentSpawner, StateStore,
};
use harw_protocol::items::TurnItem;
use harw_session_store::{
    CancelRequest, JobListQuery, JobStore, RecordKind, SessionStoreError, SessionStoreResult,
    TranscriptStore,
};
use harw_types::background_result::{BackgroundResult, BackgroundSource};
use harw_types::{ApprovalActor, ItemId, SessionId, TenantId, ToolCallId, WorkId, WorkspaceId};
use serde_json::Value;

use crate::DriverBridgeError;
use crate::bridge::{CoreSession, CoreSessionFactory};
use crate::children::{self, ChildLink};

/// Reason recorded for a waiting job that was cancelled with its session.
const STOPPED: &str = "the hosted session was stopped while this agent job was waiting";

/// Pause between two looks at the ledger while a job is open there.
const LEDGER_POLL: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(5)
};

const LEDGER_PAGE: usize = 100;

/// Older results do not open a chat by themselves after a host start.
const RECENT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Model text below every result that is no success.
const NOT_REPEATED: &str = "Es wurde nichts wiederholt. Bereits ausgeführte Schritte bleiben \
     bestehen; prüfe den Stand, bevor du einen neuen Versuch startest.";

/// The child whose end `result` reports.
fn finished_child(result: &BackgroundResult) -> Option<&SessionId> {
    match result.source() {
        BackgroundSource::ChildCompletion { child, .. } => Some(child),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Results waiting for a turn
// ---------------------------------------------------------------------------

/// A result that no longer sits in the mailbox of the current spawner.
#[derive(Clone)]
pub(crate) struct Handoff {
    pub(crate) result: BackgroundResult,
    /// Goes along with the next turn but wakes nobody.
    pub(crate) quiet: bool,
    /// The job never ran. If its call was answered with an error, the start
    /// was refused and there is nothing to report.
    unstarted: bool,
}

impl Handoff {
    pub(crate) fn id(&self) -> &ItemId {
        self.result.id()
    }

    fn child(&self) -> Option<&SessionId> {
        finished_child(&self.result)
    }

    /// Whether `results` already report the end of the same child.
    pub(crate) fn is_in(&self, results: &[BackgroundResult]) -> bool {
        self.child().is_some_and(|child| {
            results
                .iter()
                .any(|result| finished_child(result) == Some(child))
        })
    }
}

/// What a retired core did not deliver. A question is left out: its child was
/// cancelled and nobody can answer it any more.
pub(crate) fn retired(
    background: &BackgroundChildren,
    comms: &ChildComms,
    session: &SessionId,
) -> Vec<Handoff> {
    let cancelled: HashSet<SessionId> = background
        .peek_notices(session)
        .into_iter()
        .filter(|notice| notice.status == BackgroundStatus::Cancelled)
        .map(|notice| notice.child)
        .collect();
    children::pending_results(background, comms, session)
        .into_iter()
        .filter(|result| {
            !matches!(
                result.source(),
                BackgroundSource::ChildMessage { question: true, .. }
            )
        })
        .map(|result| Handoff {
            quiet: finished_child(&result).is_some_and(|child| cancelled.contains(child)),
            result,
            unstarted: false,
        })
        .collect()
}

/// Results of retired cores and of the ledger, until a turn has taken them.
/// A leaf lock.
#[derive(Default)]
pub(crate) struct Carried(Mutex<HashMap<SessionId, Vec<Handoff>>>);

impl Carried {
    /// Add `results`. The first report of a child stays the only one.
    pub(crate) fn keep(&self, session: &SessionId, results: Vec<Handoff>) {
        if results.is_empty() {
            return;
        }
        if let Ok(mut table) = self.0.lock() {
            let kept = table.entry(session.clone()).or_default();
            for result in results {
                let known = kept.iter().any(|old| {
                    old.id() == result.id()
                        || (result.child().is_some() && old.child() == result.child())
                });
                if !known {
                    kept.push(result);
                }
            }
        }
    }

    pub(crate) fn waiting(&self, session: &SessionId) -> Vec<Handoff> {
        self.0
            .lock()
            .ok()
            .and_then(|table| table.get(session).cloned())
            .unwrap_or_default()
    }

    /// The waiting results the host has to hear about.
    pub(crate) fn waking(&self, session: &SessionId) -> Vec<BackgroundResult> {
        self.waiting(session)
            .into_iter()
            .filter(|handoff| !handoff.quiet)
            .map(|handoff| handoff.result)
            .collect()
    }

    pub(crate) fn wakes(&self, session: &SessionId) -> bool {
        self.0.lock().is_ok_and(|table| {
            table
                .get(session)
                .is_some_and(|kept| kept.iter().any(|handoff| !handoff.quiet))
        })
    }

    fn holds(&self, session: &SessionId, child: &SessionId) -> bool {
        self.0.lock().is_ok_and(|table| {
            table
                .get(session)
                .is_some_and(|kept| kept.iter().any(|handoff| handoff.child() == Some(child)))
        })
    }

    /// Forget exactly these results.
    pub(crate) fn settle(&self, session: &SessionId, ids: &[ItemId]) {
        if ids.is_empty() {
            return;
        }
        if let Ok(mut table) = self.0.lock()
            && let Some(kept) = table.get_mut(session)
        {
            kept.retain(|handoff| !ids.contains(handoff.id()));
            if kept.is_empty() {
                table.remove(session);
            }
        }
    }

    pub(crate) fn forget(&self, session: &SessionId) {
        if let Ok(mut table) = self.0.lock() {
            table.remove(session);
        }
    }
}

// ---------------------------------------------------------------------------
// Proof of delivery
// ---------------------------------------------------------------------------

/// What the transcript of a session says about its child agents.
#[derive(Default)]
pub(crate) struct Evidence {
    /// Children whose end was delivered.
    children: HashSet<SessionId>,
    /// Ids of all delivered results.
    items: HashSet<ItemId>,
    /// Tool calls answered with an error.
    refused: HashSet<ToolCallId>,
}

impl Evidence {
    /// Read the raw records: they still hold rows that a compaction or a
    /// rewind took out of the history. No transcript means no delivery; any
    /// other error leaves the answer unknown.
    fn read(root: &Path, session: &SessionId) -> SessionStoreResult<Self> {
        let mut evidence = Self::default();
        let reader = match TranscriptStore::new(root).reader(session) {
            Ok(reader) => reader,
            Err(SessionStoreError::NotFound { .. }) => return Ok(evidence),
            Err(error) => return Err(error),
        };
        for record in reader {
            let record = record?;
            if record.kind != RecordKind::Item {
                continue;
            }
            let kind = text(&record.payload, "/type");
            if kind == Some("tool_result") {
                if text(&record.payload, "/result/status") == Some("error")
                    && let Some(call) = text(&record.payload, "/call_id")
                {
                    evidence.refused.insert(ToolCallId::from_str(call));
                }
            } else if kind == Some("background_result")
                && let TurnItem::BackgroundResult(item) = serde_json::from_value(record.payload)?
            {
                evidence.items.insert(item.result.id().clone());
                if let Some(child) = finished_child(&item.result) {
                    evidence.children.insert(child.clone());
                }
            }
        }
        Ok(evidence)
    }

    /// Whether nothing of `handoff` is left to deliver.
    pub(crate) fn covers(&self, handoff: &Handoff) -> bool {
        if self.items.contains(handoff.id())
            || handoff
                .child()
                .is_some_and(|child| self.children.contains(child))
        {
            return true;
        }
        handoff.unstarted
            && matches!(
                handoff.result.source(),
                BackgroundSource::ChildCompletion { handoff: Some(call), .. }
                    if self.refused.contains(call)
            )
    }
}

/// [`Evidence::read`] off the async workers; `None` = unknown.
pub(crate) async fn evidence(root: PathBuf, session: SessionId) -> Option<Evidence> {
    tokio::task::spawn_blocking(move || Evidence::read(&root, &session))
        .await
        .ok()?
        .ok()
}

// ---------------------------------------------------------------------------
// Ledger
// ---------------------------------------------------------------------------

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

/// How a job ended, as far as the ledger can tell.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    Succeeded,
    Cancelled,
    /// Failed, timed out or without a recorded outcome: what the child did
    /// before is not known.
    Uncertain,
}

struct End {
    ending: Ending,
    /// Result text or reason.
    detail: Option<String>,
    /// Somebody cancelled the job, or its core was replaced; it did not just
    /// break off.
    orderly: bool,
    unstarted: bool,
    at: SystemTime,
    elapsed: Duration,
}

/// The parts of an agent job this module looks at.
struct Row {
    work: WorkId,
    root: SessionId,
    parent: SessionId,
    child: SessionId,
    role: String,
    call: ToolCallId,
    tenant: TenantId,
    workspace: WorkspaceId,
    lease_until: Option<SystemTime>,
    /// `None` while the job is open.
    end: Option<End>,
}

/// The agent jobs in `jobs`, only those below `root` if given. A row that does
/// not name its root (written by an older version) belongs to nobody here.
fn rows(jobs: &JobStore, root: Option<&SessionId>) -> SessionStoreResult<Vec<Row>> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let page = jobs.list(&JobListQuery {
            states: None,
            holder: None,
            limit: LEDGER_PAGE,
            cursor,
        })?;
        for job in page.jobs {
            if text(&job.input, "/kind") != Some("agent") {
                continue;
            }
            let (Some(owner), Some(child), Some(parent), Some(role), Some(call)) = (
                text(&job.input, "/root_session_id"),
                text(&job.input, "/child_id"),
                text(&job.input, "/recovery/snapshot/parent"),
                text(&job.input, "/recovery/snapshot/role"),
                text(&job.input, "/recovery/snapshot/handoff_call_id"),
            ) else {
                continue;
            };
            if root.is_some_and(|root| root.as_str() != owner)
                || text(&job.input, "/recovery/snapshot/child") != Some(child)
            {
                continue;
            }
            let disposition = job.disposition();
            let end = if disposition.is_final() {
                let (at, outcome) = match &job.completion {
                    Some(completion) => (
                        SystemTime::from(completion.completed_at),
                        serde_json::to_value(&completion.outcome)?,
                    ),
                    None => (SystemTime::from(job.job.updated_at), Value::Null),
                };
                let ending = match disposition.as_str() {
                    "succeeded" if job.completion.is_some() => Ending::Succeeded,
                    "cancelled" => Ending::Cancelled,
                    _ => Ending::Uncertain,
                };
                let detail = text(&outcome, "/detail/result/text")
                    .or_else(|| text(&outcome, "/detail/reason"))
                    .map(str::to_owned);
                Some(End {
                    ending,
                    orderly: ending == Ending::Cancelled
                        && (job.cancellation.is_some()
                            || matches!(
                                detail.as_deref(),
                                Some(STOPPED | CORE_REPLACED_REASON)
                            )),
                    detail,
                    unstarted: ending == Ending::Cancelled && job.lease_epoch == 0,
                    at,
                    elapsed: at
                        .duration_since(SystemTime::from(job.submitted_at))
                        .unwrap_or_default(),
                })
            } else {
                None
            };
            rows.push(Row {
                root: SessionId::from_str(owner),
                parent: SessionId::from_str(parent),
                child: SessionId::from_str(child),
                role: role.to_owned(),
                call: ToolCallId::from_str(call),
                tenant: job.scope.tenant().clone(),
                workspace: job.scope.workspace().clone(),
                lease_until: job
                    .lease
                    .as_ref()
                    .map(|lease| SystemTime::from(lease.expires_at)),
                end,
                work: job.job.id,
            });
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(rows);
        }
    }
}

impl Row {
    /// The result of a finished job, in the wording of the in-memory notice.
    /// It is the same on every call. `None` while the job is open or when its
    /// ids are not valid.
    fn handoff(&self) -> Option<Handoff> {
        let end = self.end.as_ref()?;
        let verb = match end.ending {
            Ending::Succeeded => "fertig",
            Ending::Cancelled => "abgebrochen",
            Ending::Uncertain => "ohne gesichertes Ergebnis beendet",
        };
        let mut body = format!(
            "[Hintergrund-Agent {} {} {verb} nach {} s]",
            self.role,
            self.child,
            end.elapsed.as_secs()
        );
        let fallback = (end.ending == Ending::Succeeded).then_some("agent completed");
        if let Some(detail) = end.detail.as_deref().or(fallback) {
            body.push('\n');
            body.push_str(&cap_child_return_text(detail, CHILD_RETURN_MAX_BYTES));
        }
        if end.ending != Ending::Succeeded {
            body.push('\n');
            body.push_str(NOT_REPEATED);
        }
        Some(Handoff {
            result: BackgroundResult::capture_with_id(
                ItemId::from_str(format!("agent-job:{}", self.work)),
                self.parent.clone(),
                BackgroundSource::ChildCompletion {
                    child: self.child.clone(),
                    handoff: Some(self.call.clone()),
                },
                body,
            )?,
            quiet: end.orderly,
            unstarted: end.unstarted,
        })
    }
}

/// The ledger of one published session, narrowed to that session.
pub(crate) struct ChildLedger {
    jobs: Arc<JobStore>,
    /// Knows which children end only because their core is replaced.
    store: Arc<dyn StateStore>,
    /// Root of the transcripts that prove a delivery.
    transcripts: PathBuf,
    session: SessionId,
    tenant: TenantId,
    workspace: WorkspaceId,
    /// Recorded for a job that is cancelled with the session.
    actor: Option<ApprovalActor>,
}

/// One look at the ledger.
struct Scan {
    /// Undelivered results, oldest first.
    found: Vec<Handoff>,
    /// Whether another look is worth it.
    open: bool,
}

impl ChildLedger {
    /// `None` without a ledger, and where no transcript could prove a delivery.
    pub(crate) fn of(core: &CoreSession) -> Option<Self> {
        let jobs = Arc::clone(core.agent_jobs.as_ref()?);
        let session = core.session.id().clone();
        let context = core.session.spawn_context()?;
        let workspace = context.sandbox.workspace();
        let (transcripts, _) = core.store.archive_journal_binding(&session)?;
        Some(Self {
            jobs,
            store: Arc::clone(&core.store),
            transcripts,
            session,
            tenant: workspace.tenant().clone(),
            workspace: workspace.workspace().clone(),
            actor: context.approval_actor.clone(),
        })
    }

    /// Mark the running agents of a core that is about to be replaced, before
    /// they are cancelled. One that was already cancelled keeps its reason.
    /// Without the mark an agent wakes the chat once.
    pub(crate) fn mark_replaced(&self, spawner: &ManagedAgentSpawner) {
        let running = spawner
            .list_descendants_for(&self.session)
            .into_iter()
            .filter(|record| !record.status.is_terminal())
            .filter(|record| {
                spawner
                    .child_cancel_token(&record.child)
                    .is_none_or(|token| !token.is_cancelled())
            });
        for record in running {
            if self.store.declare_core_replaced(&record.child).is_err() {
                tracing::warn!("session driver: a replaced agent could not be marked");
            }
        }
    }

    fn owns(&self, row: &Row) -> bool {
        row.root == self.session && row.tenant == self.tenant && row.workspace == self.workspace
    }

    /// Look for undelivered results of direct children. `settled` collects the
    /// children that need no further look at the transcript.
    ///
    /// # Errors
    /// The ledger or the transcript cannot be read; nothing is known then.
    fn scan(
        &self,
        background: &BackgroundChildren,
        carried: &Carried,
        settled: &mut HashSet<SessionId>,
    ) -> SessionStoreResult<Scan> {
        let mut open = false;
        let mut ended = Vec::new();
        // The order matters: a child becomes known before its job can end, and
        // it leaves the mailbox only after the transcript has its result.
        for row in rows(&self.jobs, Some(&self.session))? {
            if !self.owns(&row)
                || row.parent != self.session
                || settled.contains(&row.child)
                || background
                    .run_for(&self.session, row.child.as_str())
                    .is_some()
            {
                continue;
            }
            if row.end.is_none() {
                open = true;
            } else if !carried.holds(&self.session, &row.child) {
                ended.push(row);
            }
        }
        let mailbox: HashSet<SessionId> = background
            .peek_notices(&self.session)
            .into_iter()
            .map(|notice| notice.child)
            .collect();
        ended.retain(|row| !mailbox.contains(&row.child));
        let mut found = Vec::new();
        if !ended.is_empty() {
            let evidence = Evidence::read(&self.transcripts, &self.session)?;
            ended.sort_by_key(|row| row.end.as_ref().map(|end| end.at));
            for row in ended {
                match row.handoff() {
                    Some(handoff) if !evidence.covers(&handoff) => found.push(handoff),
                    Some(_) => {
                        settled.insert(row.child);
                    }
                    None => {
                        tracing::warn!("session driver: a finished agent job has invalid ids");
                        settled.insert(row.child);
                    }
                }
            }
        }
        Ok(Scan { found, open })
    }

    /// Cancel the open jobs of the session that nobody runs, so that no later
    /// core recovers them. Blocking.
    ///
    /// A job whose process has just died still has a live lease (at most about
    /// 30 s); it is left alone.
    pub(crate) fn cancel_waiting(&self, spawner: &ManagedAgentSpawner) {
        let Some(actor) = &self.actor else {
            return;
        };
        let Ok(rows) = rows(&self.jobs, Some(&self.session)) else {
            tracing::warn!("session driver: waiting agent jobs could not be listed");
            return;
        };
        for row in rows {
            let now = SystemTime::now();
            if row.end.is_some()
                || !self.owns(&row)
                || row.lease_until.is_some_and(|until| until > now)
                || spawner.child_record(&row.child).is_some()
                || spawner
                    .background_children()
                    .run_for(&row.parent, row.child.as_str())
                    .is_some()
            {
                continue;
            }
            let Ok(cancelled_at) = now.try_into() else {
                return;
            };
            let request = CancelRequest {
                cancelled_at,
                cancelled_by: actor.clone(),
                reason: STOPPED.to_owned(),
            };
            if self.jobs.cancel(&row.work, &request).is_err() {
                tracing::warn!("session driver: a waiting agent job could not be cancelled");
            }
        }
    }
}

/// Take undelivered results from the ledger and wake the host for them, at
/// once and again while a job is open there or the last look failed. It keeps
/// neither the spawner nor the core alive.
pub(crate) async fn watch_ledger(
    ledger: Arc<ChildLedger>,
    background: Arc<BackgroundChildren>,
    carried: Arc<Carried>,
    link: Arc<ChildLink>,
) {
    let mut settled = HashSet::new();
    let mut unreadable = false;
    loop {
        let pass = {
            let ledger = Arc::clone(&ledger);
            let background = Arc::clone(&background);
            let carried = Arc::clone(&carried);
            let mut settled = std::mem::take(&mut settled);
            tokio::task::spawn_blocking(move || {
                let scan = ledger.scan(&background, &carried, &mut settled);
                (scan, settled)
            })
            .await
        };
        let scan = match pass {
            Ok((scan, seen)) => {
                settled = seen;
                scan.ok()
            }
            Err(_) => None,
        };
        match scan {
            Some(scan) => {
                unreadable = false;
                if !scan.found.is_empty() {
                    carried.keep(&ledger.session, scan.found);
                    link.wake();
                }
                if !scan.open {
                    return;
                }
            }
            None => {
                // Unknown is not "nothing to do".
                if !std::mem::replace(&mut unreadable, true) {
                    tracing::warn!(
                        "session driver: finished agent jobs cannot be checked; trying again"
                    );
                }
            }
        }
        tokio::time::sleep(LEDGER_POLL).await;
    }
}

/// Announce the carried results of `session` again once its transcript can be
/// read. A turn could not check them, and the host does not ask a second time.
/// Ends without a word when nothing that wakes the chat is left.
pub(crate) async fn announce_when_readable(
    transcripts: PathBuf,
    session: SessionId,
    carried: Arc<Carried>,
    link: Arc<ChildLink>,
) {
    loop {
        tokio::time::sleep(LEDGER_POLL).await;
        if !carried.wakes(&session) {
            return;
        }
        if evidence(transcripts.clone(), session.clone())
            .await
            .is_some()
        {
            link.forget_reported();
            link.wake();
            return;
        }
    }
}

/// Sessions in the factory's ledger with an open job, or with a recent result
/// that would wake them. Blocking; reads each transcript at most once.
///
/// # Errors
/// [`DriverBridgeError::Store`] when the ledger cannot be read.
pub(crate) fn waiting_sessions(
    factory: &dyn CoreSessionFactory,
) -> Result<Vec<SessionId>, DriverBridgeError> {
    let (Some(jobs), Some(store)) = (factory.agent_job_store(), factory.archive_state_store())
    else {
        return Ok(Vec::new());
    };
    let rows = rows(&jobs, None)
        .map_err(|_| DriverBridgeError::Store("the agent job ledger cannot be read".to_owned()))?;
    let mut roots: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for row in rows {
        if row.parent == row.root {
            roots
                .entry(row.root.as_str().to_owned())
                .or_default()
                .push(row);
        }
    }
    let now = SystemTime::now();
    let mut waiting = Vec::new();
    for (root, rows) in roots {
        let session = SessionId::from_str(root);
        if rows.iter().any(|row| row.end.is_none()) {
            waiting.push(session);
            continue;
        }
        let results: Vec<Handoff> = rows
            .iter()
            .filter(|row| {
                row.end.as_ref().is_some_and(|end| {
                    now.duration_since(end.at).map_or(true, |age| age <= RECENT)
                })
            })
            .filter_map(Row::handoff)
            .filter(|handoff| !handoff.quiet)
            .collect();
        if results.is_empty() {
            continue;
        }
        let Some((transcripts, _)) = store.archive_journal_binding(&session) else {
            continue;
        };
        match Evidence::read(&transcripts, &session) {
            Ok(evidence) => {
                if results.iter().any(|handoff| !evidence.covers(handoff)) {
                    waiting.push(session);
                }
            }
            Err(_) => tracing::warn!(
                "session driver: a transcript cannot be read; its agent results wait"
            ),
        }
    }
    Ok(waiting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::SessionWiring;
    use harw_core::{ConversationHistory, SessionManager, TranscriptStateStore};
    use harw_protocol::items::{BackgroundResultItem, ToolCallResult, ToolResultItem};
    use harw_session_host::driver::{DriverEvent, EventSink};
    use harw_types::{ThreadRef, TurnId};
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const SUBMITTED: &str = "2020-01-01T00:00:00Z";
    const ENDED: &str = "2020-01-01T00:00:05Z";

    #[derive(Default)]
    struct Ready(Mutex<usize>);

    impl EventSink for Ready {
        fn emit(&self, event: DriverEvent) {
            if matches!(event, DriverEvent::BackgroundResultsReady)
                && let Ok(mut count) = self.0.lock()
            {
                *count += 1;
            }
        }
    }

    impl Ready {
        fn count(&self) -> usize {
            self.0.lock().map_or(0, |count| *count)
        }
    }

    fn succeeded() -> Value {
        json!({"kind": "succeeded", "detail": {"result": {"text": "found it"}}})
    }

    fn failed(reason: &str) -> Value {
        json!({"kind": "failed", "detail": {"reason": reason}})
    }

    /// The stored form of an open agent job right below `root`.
    fn job(root: &SessionId, child: &str) -> Value {
        json!({
            "job": {
                "id": format!("work-{child}"),
                "kind": {"custom": "agent"},
                "state": "ready",
                "budget": {"max_tokens": null, "max_wall": null, "max_tool_calls": null},
                "usage": {"tokens": 0, "wall": "PT0S", "tool_calls": 0},
                "retry": {
                    "max_attempts": 3,
                    "base_delay": "PT1S",
                    "factor": 2.0,
                    "max_delay": "PT10S"
                },
                "attempts": 0,
                "created_at": SUBMITTED,
                "updated_at": SUBMITTED
            },
            "scope": {
                "tenant": "tenant",
                "workspace": "workspace",
                "submitter": {"kind": "operator", "id": "owner"}
            },
            "input": {
                "kind": "agent",
                "child_id": child,
                "root_session_id": root.as_str(),
                "recovery": {"snapshot": {
                    "child": child,
                    "parent": root.as_str(),
                    "role": "explorer",
                    "handoff_call_id": format!("call-{child}")
                }}
            },
            "submitted_at": SUBMITTED,
            "not_before": SUBMITTED,
            "lease": null,
            "lease_epoch": 1,
            "completion": null,
            "cancellation": null,
            "revision": 1
        })
    }

    fn ended(root: &SessionId, child: &str, outcome: Value) -> Value {
        let mut row = job(root, child);
        row["job"]["state"] = match outcome["kind"].as_str() {
            Some("succeeded") => json!("completed"),
            _ => outcome["kind"].clone(),
        };
        row["completion"] = json!({"completed_at": ENDED, "outcome": outcome});
        row
    }

    fn cancelled(root: &SessionId, child: &str, reason: &str) -> Value {
        let outcome = json!({"kind": "cancelled", "detail": {"reason": reason}});
        let mut row = ended(root, child, outcome);
        row["cancellation"] = json!({
            "cancelled_at": ENDED,
            "cancelled_by": {"kind": "operator", "id": "owner"},
            "reason": reason
        });
        row
    }

    struct Fixture {
        dir: tempfile::TempDir,
        jobs: Arc<JobStore>,
        store: Arc<TranscriptStateStore>,
        session: SessionId,
        background: Arc<BackgroundChildren>,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let store = TranscriptStateStore::new(
                TranscriptStore::new(&dir.path().join("sessions")),
                |session| ThreadRef::from_str(session.as_str()),
            );
            Ok(Self {
                jobs: Arc::new(JobStore::new(&dir.path().join("state"))),
                store: Arc::new(store),
                session: SessionId::new(),
                background: Arc::default(),
                dir,
            })
        }

        fn admit(&self, row: Value) -> TestResult {
            Ok(self.jobs.admit(&serde_json::from_value(row)?)?)
        }

        fn ledger(&self) -> ChildLedger {
            ChildLedger {
                jobs: Arc::clone(&self.jobs),
                store: Arc::clone(&self.store) as _,
                transcripts: self.dir.path().join("sessions"),
                session: self.session.clone(),
                tenant: TenantId::from_str("tenant"),
                workspace: WorkspaceId::from_str("workspace"),
                actor: Some(ApprovalActor::Operator {
                    id: "owner".to_owned(),
                }),
            }
        }

        fn scan(&self) -> SessionStoreResult<Scan> {
            self.ledger()
                .scan(&self.background, &Carried::default(), &mut HashSet::new())
        }

        fn only(&self) -> TestResult<Handoff> {
            let mut found = self.scan()?.found;
            match (found.pop(), found.is_empty()) {
                (Some(handoff), true) => Ok(handoff),
                _ => Err("expected exactly one result".into()),
            }
        }

        async fn record(&self, item: TurnItem) -> TestResult {
            Ok(self.store.save_turn(&self.session, &item).await?)
        }
    }

    fn delivered(result: BackgroundResult) -> TurnItem {
        TurnItem::BackgroundResult(BackgroundResultItem {
            turn: TurnId::new(),
            result,
        })
    }

    #[tokio::test]
    async fn a_finished_job_is_found_until_the_transcript_has_its_result() -> TestResult {
        let fx = Fixture::new()?;
        fx.admit(ended(&fx.session, "child", succeeded()))?;
        let handoff = fx.only()?;
        assert_eq!(handoff.id().as_str(), "agent-job:work-child");
        assert_eq!(
            handoff.result.body(),
            "[Hintergrund-Agent explorer child fertig nach 5 s]\nfound it"
        );
        assert!(!handoff.quiet);
        assert_eq!(fx.only()?.result, handoff.result);

        // The in-memory path delivers the same child under another id.
        let twin = BackgroundResult::capture(
            fx.session.clone(),
            handoff.result.source().clone(),
            "delivered by the live core".to_owned(),
        )
        .ok_or("no result")?;
        fx.record(delivered(twin)).await?;
        assert!(fx.scan()?.found.is_empty());
        let mut compacted = ConversationHistory::new();
        compacted.push_user_text("summary");
        fx.store.save_history(&fx.session, &compacted).await?;
        assert!(fx.scan()?.found.is_empty());
        Ok(())
    }

    #[test]
    fn an_unknown_outcome_is_never_called_a_success() -> TestResult {
        for outcome in [
            failed("worker lease expired and retry budget is exhausted"),
            failed("timed_out: 60 s"),
        ] {
            let fx = Fixture::new()?;
            fx.admit(ended(&fx.session, "child", outcome))?;
            let handoff = fx.only()?;
            assert!(!handoff.quiet);
            let body = handoff.result.body();
            assert!(body.contains("ohne gesichertes Ergebnis beendet"), "{body}");
            assert!(body.ends_with(NOT_REPEATED), "{body}");
            assert!(!body.contains("fertig"), "{body}");
        }
        // Final, but without a recorded outcome.
        let fx = Fixture::new()?;
        let mut row = job(&fx.session, "child");
        row["job"]["state"] = json!("completed");
        fx.admit(row)?;
        let body = fx.only()?.result.body().to_owned();
        assert!(body.contains("ohne gesichertes Ergebnis beendet"), "{body}");
        Ok(())
    }

    #[tokio::test]
    async fn an_orderly_cancellation_is_quiet_and_a_refused_start_is_nothing() -> TestResult {
        let fx = Fixture::new()?;
        let mut row = cancelled(&fx.session, "child", "stopped by the owner");
        row["lease_epoch"] = json!(0);
        fx.admit(row)?;
        let handoff = fx.only()?;
        assert!(handoff.quiet);
        assert!(handoff.result.body().contains(" abgebrochen nach 5 s]"));
        assert!(handoff.result.body().contains("stopped by the owner"));

        fx.record(TurnItem::ToolResult(ToolResultItem {
            id: ItemId::new(),
            call_id: ToolCallId::from_str("call-child"),
            result: ToolCallResult::Error {
                message: "refused".to_owned(),
            },
            duration_ms: 0,
            trust: Default::default(),
        }))
        .await?;
        assert!(fx.scan()?.found.is_empty());

        // A job that ran and broke off is reported in spite of the error.
        let mut broken = cancelled(&fx.session, "child-2", "agent cancelled: Budget");
        broken["cancellation"] = Value::Null;
        fx.admit(broken)?;
        assert!(!fx.only()?.quiet);
        Ok(())
    }

    #[test]
    fn only_the_recorded_replacement_reason_keeps_the_chat_quiet() -> TestResult {
        for (reason, quiet) in [
            (CORE_REPLACED_REASON.to_owned(), true),
            // Also used for aborted siblings and withdrawn rights.
            ("agent cancelled: Parent".to_owned(), false),
            (format!("{CORE_REPLACED_REASON}!"), false),
        ] {
            let fx = Fixture::new()?;
            let mut row = cancelled(&fx.session, "child", &reason);
            row["cancellation"] = Value::Null;
            fx.admit(row)?;
            assert_eq!(fx.only()?.quiet, quiet, "{reason}");
        }
        // The same words of a failed job are no orderly end.
        let fx = Fixture::new()?;
        fx.admit(ended(&fx.session, "child", failed(CORE_REPLACED_REASON)))?;
        assert!(!fx.only()?.quiet);
        Ok(())
    }

    #[test]
    fn rows_of_others_and_children_known_in_memory_are_left_alone() -> TestResult {
        let fx = Fixture::new()?;
        let own = |child: &str| ended(&fx.session, child, succeeded());
        fx.admit(ended(&SessionId::new(), "foreign-root", succeeded()))?;
        let mut row = own("no-root");
        row["input"]
            .as_object_mut()
            .ok_or("no input")?
            .remove("root_session_id");
        fx.admit(row)?;
        for (child, pointer) in [
            ("foreign-tenant", "/scope/tenant"),
            ("foreign-workspace", "/scope/workspace"),
            ("nested", "/input/recovery/snapshot/parent"),
            ("mismatch", "/input/recovery/snapshot/child"),
            ("no-agent", "/input/kind"),
        ] {
            let mut row = own(child);
            *row.pointer_mut(pointer).ok_or("no such field")? = json!("other");
            fx.admit(row)?;
        }
        fx.admit(own("live"))?;
        let live = SessionId::from_str("live");
        fx.background.register(&live, &fx.session, "explorer", None);
        let scan = fx.scan()?;
        assert!(scan.found.is_empty());
        assert!(!scan.open);
        fx.background
            .finish(&live, BackgroundStatus::Completed, "found it".to_owned());
        assert!(fx.scan()?.found.is_empty());

        // A running job, for example one that waits for a right, is no result.
        fx.admit(job(&fx.session, "waiting"))?;
        let scan = fx.scan()?;
        assert!(scan.found.is_empty());
        assert!(scan.open);
        Ok(())
    }

    #[test]
    fn an_unreadable_transcript_proves_nothing() -> TestResult {
        let fx = Fixture::new()?;
        fx.admit(ended(&fx.session, "child", succeeded()))?;
        let store = TranscriptStore::new(&fx.dir.path().join("sessions"));
        std::fs::create_dir_all(store.root())?;
        std::fs::write(store.transcript_path(&fx.session)?, b"{\"torn\"")?;
        assert!(fx.scan().is_err());
        Ok(())
    }

    #[test]
    fn a_child_is_carried_once_and_quiet_results_wake_nobody() -> TestResult {
        let fx = Fixture::new()?;
        fx.admit(ended(&fx.session, "done", succeeded()))?;
        fx.admit(cancelled(&fx.session, "stopped", STOPPED))?;
        let carried = Carried::default();
        let found = fx.scan()?.found;
        assert_eq!(found.len(), 2);
        carried.keep(&fx.session, found.clone());
        carried.keep(&fx.session, found);
        assert_eq!(carried.waiting(&fx.session).len(), 2);
        let waking = carried.waking(&fx.session);
        assert_eq!(waking.len(), 1);
        let done = waking.first().ok_or("nothing wakes")?.id().clone();
        carried.settle(&fx.session, std::slice::from_ref(&done));
        assert!(!carried.wakes(&fx.session));
        assert_eq!(carried.waiting(&fx.session).len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn the_watcher_wakes_the_host_once_and_ends_with_the_last_job() -> TestResult {
        let fx = Fixture::new()?;
        fx.admit(ended(&fx.session, "child", succeeded()))?;
        fx.admit(job(&fx.session, "waiting"))?;
        let carried = Arc::new(Carried::default());
        let link = Arc::new(ChildLink::default());
        let sink = Arc::new(Ready::default());
        link.bind(Arc::clone(&sink) as _);
        let reporter = tokio::spawn(children::watch_results(
            Arc::clone(&fx.background),
            Arc::default(),
            Arc::clone(&carried),
            fx.session.clone(),
            Arc::clone(&link),
        ));
        let watcher = tokio::spawn(watch_ledger(
            Arc::new(fx.ledger()),
            Arc::clone(&fx.background),
            Arc::clone(&carried),
            Arc::clone(&link),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(sink.count(), 1);
        assert!(!watcher.is_finished());

        let manager = SessionManager::new(tokio::sync::mpsc::unbounded_channel().0);
        let spawner = ManagedAgentSpawner::new(
            Arc::new(Mutex::new(manager)),
            harw_core::ChildLimits::conservative(),
        );
        fx.ledger().cancel_waiting(&spawner);
        tokio::time::timeout(Duration::from_secs(10), watcher).await??;
        assert_eq!(carried.waiting(&fx.session).len(), 2);
        assert_eq!(sink.count(), 1);
        reporter.abort();
        Ok(())
    }

    #[test]
    fn stopping_a_session_cancels_only_its_own_waiting_jobs() -> TestResult {
        let fx = Fixture::new()?;
        let other = SessionId::new();
        fx.admit(job(&fx.session, "waiting"))?;
        fx.admit(job(&other, "foreign"))?;
        let mut running = job(&fx.session, "running");
        running["job"]["state"] = json!("running");
        running["lease"] = json!({
            "work_id": "work-running",
            "holder": "harw-agent-runtime",
            "epoch": 1,
            "nonce": "nonce",
            "acquired_at": SUBMITTED,
            "heartbeat_at": SUBMITTED,
            "expires_at": "2999-01-01T00:00:00Z",
            "ttl": "PT30S"
        });
        fx.admit(running)?;
        let manager = SessionManager::new(tokio::sync::mpsc::unbounded_channel().0);
        let spawner = ManagedAgentSpawner::new(
            Arc::new(Mutex::new(manager)),
            harw_core::ChildLimits::conservative(),
        );
        fx.ledger().cancel_waiting(&spawner);
        let disposition = |child: &str| -> TestResult<&'static str> {
            let work = WorkId::from_str(format!("work-{child}"));
            Ok(fx.jobs.get(&work)?.disposition().as_str())
        };
        assert_eq!(disposition("waiting")?, "cancelled");
        assert_eq!(disposition("foreign")?, "active");
        assert_eq!(disposition("running")?, "active");
        let handoff = fx.only()?;
        assert!(handoff.quiet);
        Ok(())
    }

    struct Ledgers(Arc<JobStore>, Arc<TranscriptStateStore>);

    impl CoreSessionFactory for Ledgers {
        fn archive_state_store(&self) -> Option<&dyn StateStore> {
            Some(self.1.as_ref())
        }

        fn agent_job_store(&self) -> Option<Arc<JobStore>> {
            Some(Arc::clone(&self.0))
        }

        fn build(
            &self,
            _: &SessionId,
            _: Option<&str>,
            _: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            Err(DriverBridgeError::Runtime("not built here".to_owned()))
        }
    }

    #[tokio::test]
    async fn a_host_start_finds_open_jobs_and_recent_undelivered_results() -> TestResult {
        let fx = Fixture::new()?;
        // Only the store has a clock in its own type.
        let now = CancelRequest {
            cancelled_at: SystemTime::now().try_into()?,
            cancelled_by: ApprovalActor::Operator {
                id: "owner".to_owned(),
            },
            reason: String::new(),
        }
        .cancelled_at
        .to_string();
        let recent = |mut row: Value| {
            row["completion"]["completed_at"] = json!(now);
            row
        };
        let open = SessionId::from_str("a-open");
        let ready = SessionId::from_str("b-ready");
        fx.admit(job(&open, "one"))?;
        fx.admit(recent(ended(&ready, "two", succeeded())))?;
        let old = SessionId::from_str("c-old");
        fx.admit(ended(&old, "three", succeeded()))?;
        let quiet = SessionId::from_str("d-quiet");
        fx.admit(recent(cancelled(&quiet, "four", STOPPED)))?;
        fx.admit(recent(ended(&fx.session, "five", succeeded())))?;
        let result = fx.only()?.result;
        fx.record(delivered(result)).await?;

        let factory = Ledgers(Arc::clone(&fx.jobs), Arc::clone(&fx.store));
        assert_eq!(waiting_sessions(&factory)?, [open, ready]);
        Ok(())
    }
}
