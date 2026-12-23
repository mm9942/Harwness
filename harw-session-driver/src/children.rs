//! Child agents of a hosted session: their finished results and their
//! approvals on the way to the host.
//!
//! The host's sink locks the session's slot, and the synchronous driver
//! methods run under that same lock. Nothing here therefore emits while it
//! holds a lock, and only tasks of their own emit, never a synchronous method.
//!
//! An approval is answered at most once and releases exactly one tool call.
//! Every other end (no sink, a store failure, a timeout, an ended child) is a
//! refusal.

use std::collections::{HashMap, HashSet};
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::SystemTime;

use harw_core::cancel::CancelReason;
use harw_core::child_approval::{ChildApprovalAnswer, ChildApprovalBroker, ChildApprovalRequest};
use harw_core::{BackgroundChildren, ChildComms, ManagedAgentSpawner};
use harw_protocol::ApprovalRequest;
use harw_protocol::approvals::ApprovalKind;
use harw_session_host::driver::{DriverEvent, EventSink};
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_types::background_result::BackgroundResult;
use harw_types::{
    ApprovalActor, ApprovalId, ItemId, ReviewDecision, RiskLevel, SessionId, ToolCallId, TurnId,
    WorkId,
};
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot};

use crate::DriverBridgeError;
use crate::bridge::{LiveForwarder, LiveSink, approval_summary, wire_value};
use crate::handoffs::Carried;

fn bound_sink(cell: &LiveSink) -> Option<Arc<dyn EventSink>> {
    cell.lock().ok()?.clone()
}

/// What connects the child agents of one session to the host. It outlives the
/// cached core.
#[derive(Default)]
pub(crate) struct ChildLink {
    /// Sink of the most recent leg.
    pub(crate) sink: LiveSink,
    /// Wakes the watcher: a sink was bound, or carried results were added.
    bound: Notify,
    /// Ids of waiting results the host already knows about.
    reported: Mutex<HashSet<String>>,
}

impl ChildLink {
    pub(crate) fn bind(&self, sink: Arc<dyn EventSink>) {
        if let Ok(mut cell) = self.sink.lock() {
            *cell = Some(sink);
        }
        self.wake();
    }

    /// Look at the waiting results again.
    pub(crate) fn wake(&self) {
        self.bound.notify_one();
    }

    /// Announce what still waits once more, to the watcher of the next core.
    pub(crate) fn forget_reported(&self) {
        if let Ok(mut reported) = self.reported.lock() {
            reported.clear();
        }
    }

    /// Announce every waiting result once. Without a sink nothing counts as
    /// announced; binding one triggers another look.
    fn report(&self, pending: &[BackgroundResult]) {
        let sink = bound_sink(&self.sink);
        let mut fresh = 0_usize;
        {
            let Ok(mut reported) = self.reported.lock() else {
                return;
            };
            reported.retain(|id| pending.iter().any(|result| result.id().as_str() == id));
            if sink.is_some() {
                for result in pending {
                    if reported.insert(result.id().as_str().to_owned()) {
                        fresh += 1;
                    }
                }
            }
        }
        if let Some(sink) = sink {
            for _ in 0..fresh {
                sink.emit(DriverEvent::BackgroundResultsReady);
            }
        }
    }
}

/// Finished results and messages for `session` that no turn has taken yet.
pub(crate) fn pending_results(
    background: &BackgroundChildren,
    comms: &ChildComms,
    session: &SessionId,
) -> Vec<BackgroundResult> {
    let mut seen = HashSet::new();
    background
        .peek_notices(session)
        .into_iter()
        .filter_map(|notice| notice.record())
        .chain(comms.pending_results(session))
        .filter(|result| seen.insert(result.id().as_str().to_owned()))
        .collect()
}

/// Report new results for `session` until the task is aborted: those in the
/// mailboxes and the carried ones, as one list. It keeps only these tables
/// alive, never the spawner or the runtime.
pub(crate) async fn watch_results(
    background: Arc<BackgroundChildren>,
    comms: Arc<ChildComms>,
    carried: Arc<Carried>,
    session: SessionId,
    link: Arc<ChildLink>,
) {
    loop {
        let finished = background.notified();
        let messages = comms.parent_messages_notified();
        let bound = link.bound.notified();
        tokio::pin!(finished, messages, bound);
        // The message wake-up stores no permit and these futures register on
        // their first poll, so poll them before looking at the mailboxes.
        let woken = poll_fn(|cx| {
            let by_finish = finished.as_mut().poll(cx).is_ready();
            let by_message = messages.as_mut().poll(cx).is_ready();
            let by_sink = bound.as_mut().poll(cx).is_ready();
            Poll::Ready(by_finish || by_message || by_sink)
        })
        .await;
        if woken {
            continue;
        }
        let mut waiting = pending_results(&background, &comms, &session);
        waiting.extend(carried.waking(&session));
        link.report(&waiting);
        tokio::select! {
            () = &mut finished => {}
            () = &mut messages => {}
            () = &mut bound => {}
        }
    }
}

/// Request cancellation of every unfinished agent below `session`; returns
/// how many were signalled.
pub(crate) fn cancel_descendants(
    spawner: &ManagedAgentSpawner,
    session: &SessionId,
    reason: CancelReason,
) -> usize {
    spawner
        .list_descendants_for(session)
        .iter()
        .filter(|record| !record.status.is_terminal())
        .filter(|record| spawner.request_cancellation_with_reason(&record.child, reason))
        .count()
}

/// Whether an agent below `session` has not ended yet.
pub(crate) fn has_running(spawner: &ManagedAgentSpawner, session: &SessionId) -> bool {
    spawner
        .list_descendants_for(session)
        .iter()
        .any(|record| !record.status.is_terminal())
}

/// One child agent that waits for an answer.
struct Waiter {
    /// The hosted session whose subtree the child belongs to.
    root: SessionId,
    reply: oneshot::Sender<ChildApprovalAnswer>,
    /// Ends the task that watches for the child giving up.
    _closed: LiveForwarder,
}

/// Approvals child agents wait for, by approval id.
#[derive(Default)]
pub(crate) struct ChildApprovals {
    waiting: Mutex<HashMap<String, Waiter>>,
}

impl ChildApprovals {
    /// Whether a live child below `root` waits for exactly this request.
    pub(crate) fn is_waiting(&self, root: &SessionId, request: &ApprovalId) -> bool {
        self.waiting.lock().is_ok_and(|waiting| {
            waiting
                .get(request.as_str())
                .is_some_and(|waiter| waiter.root == *root && !waiter.reply.is_closed())
        })
    }

    /// Hand the decision to the waiting child, at most once. `false`: nobody
    /// below `root` waits for it any more.
    pub(crate) fn resolve(
        &self,
        root: &SessionId,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<&str>,
    ) -> bool {
        let waiter = {
            let Ok(mut waiting) = self.waiting.lock() else {
                return false;
            };
            if waiting
                .get(request.as_str())
                .is_none_or(|waiter| waiter.root != *root)
            {
                return false;
            }
            waiting.remove(request.as_str())
        };
        let answer = match decision {
            ReviewDecision::Approved | ReviewDecision::ApprovedOnce => ChildApprovalAnswer::Approve,
            ReviewDecision::Rejected => ChildApprovalAnswer::Reject {
                reason: reason.map(str::to_owned),
            },
        };
        waiter.is_some_and(|waiter| waiter.reply.send(answer).is_ok())
    }

    /// Refuse everything that waits below `root`; returns the request ids.
    pub(crate) fn reject_all(&self, root: &SessionId) -> Vec<ApprovalId> {
        let waiters: Vec<(String, Waiter)> = {
            let Ok(mut waiting) = self.waiting.lock() else {
                return Vec::new();
            };
            let ids: Vec<String> = waiting
                .iter()
                .filter(|(_, waiter)| waiter.root == *root)
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter()
                .filter_map(|id| waiting.remove_entry(id))
                .collect()
        };
        waiters
            .into_iter()
            .map(|(id, waiter)| {
                let _ = waiter
                    .reply
                    .send(ChildApprovalAnswer::Reject { reason: None });
                ApprovalId::from_str(id)
            })
            .collect()
    }

    /// Register a waiter and the task that notices when its child gives up.
    fn wait(
        self: &Arc<Self>,
        runtime: &Handle,
        root: &SessionId,
        request: &ApprovalId,
        sink: &LiveSink,
    ) -> Option<oneshot::Receiver<ChildApprovalAnswer>> {
        let (reply, answer) = oneshot::channel();
        // One lock for both: the task looks at the table first.
        let mut waiting = self.waiting.lock().ok()?;
        let closed = runtime.spawn(watch_closed(
            Arc::clone(self),
            request.clone(),
            Arc::clone(sink),
        ));
        waiting.insert(
            request.as_str().to_owned(),
            Waiter {
                root: root.clone(),
                reply,
                _closed: LiveForwarder(closed.abort_handle()),
            },
        );
        Some(answer)
    }
}

/// Drop the waiter of a child that timed out or ended, and tell the host.
async fn watch_closed(approvals: Arc<ChildApprovals>, request: ApprovalId, sink: LiveSink) {
    let given_up = poll_fn(|cx| {
        let Ok(mut waiting) = approvals.waiting.lock() else {
            return Poll::Ready(None);
        };
        let Some(waiter) = waiting.get_mut(request.as_str()) else {
            return Poll::Ready(None);
        };
        if waiter.reply.poll_closed(cx).is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(waiting.remove(request.as_str()))
    })
    .await;
    // No await from here on: dropping the waiter aborts this very task.
    if given_up.is_some()
        && let Some(sink) = bound_sink(&sink)
    {
        sink.emit(DriverEvent::ChildApprovalClosed { request });
    }
}

/// Puts the approvals of the child agents below one hosted session in front of
/// that session's clients.
pub(crate) struct HostedApprovalBroker {
    /// The hosted session; the durable row belongs to it.
    pub(crate) root: SessionId,
    /// The root's approval actor, bound to the durable row.
    pub(crate) actor: ApprovalActor,
    pub(crate) store: ApprovalStore,
    pub(crate) sink: LiveSink,
    pub(crate) waiting: Arc<ChildApprovals>,
}

impl HostedApprovalBroker {
    /// Issue the durable row the way a parked root turn does.
    fn record(
        &self,
        call_id: &ToolCallId,
        wire: &ApprovalRequest,
    ) -> Result<(), DriverBridgeError> {
        let request = ItemId::from_str(wire.id.as_str());
        let payload = wire_value(wire)?;
        self.store
            .issue(&ApprovalRecord {
                request: request.clone(),
                session: self.root.clone(),
                call_id: call_id.clone(),
                actor: self.actor.clone(),
                issued_at: wire.requested_at,
                tenant: None,
            })
            .and_then(|()| self.store.mark_hosted_turn(&self.root, &request))
            .and_then(|()| {
                self.store
                    .bind_pending_payload(&self.root, &request, &payload)
            })
            .map_err(|error| DriverBridgeError::Store(error.to_string()))
    }
}

/// The wire form, shaped like the approval of a parked root turn.
fn wire_request(request: &ChildApprovalRequest) -> Option<ApprovalRequest> {
    let tool = request.call.name.as_str();
    let now = SystemTime::now();
    Some(ApprovalRequest {
        id: ApprovalId::new(),
        work_id: WorkId::new(),
        kind: ApprovalKind::DynamicTool {
            turn_id: TurnId::new(),
            tool_name: tool.to_owned(),
            arguments: request.call.arguments.clone(),
        },
        summary: format!(
            "{}: {}",
            request.requester_label(),
            approval_summary(tool, request.reason.as_deref())
        ),
        risk: RiskLevel::Medium,
        requested_at: now.try_into().ok()?,
        timeout_at: now.checked_add(request.timeout)?.try_into().ok()?,
        decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
    })
}

impl ChildApprovalBroker for HostedApprovalBroker {
    fn submit(
        &self,
        request: ChildApprovalRequest,
    ) -> Option<oneshot::Receiver<ChildApprovalAnswer>> {
        // A yes or no cannot answer a question; the child reports it instead.
        if request.call.name.as_str() == "ask_user" {
            return None;
        }
        let sink = bound_sink(&self.sink)?;
        let runtime = Handle::try_current().ok()?;
        let wire = wire_request(&request)?;
        if self.record(&request.call.id, &wire).is_err() {
            // The error text may name a path; the tool input must not show up.
            tracing::warn!(
                session = %self.root.as_str(),
                child = %request.child.as_str(),
                "session driver: child approval not recorded; refused"
            );
            return None;
        }
        let id = wire.id.clone();
        let answer = self.waiting.wait(&runtime, &self.root, &id, &self.sink)?;
        sink.emit(DriverEvent::ChildApprovalRequested(wire));
        // The session may have been retired before the request was shown; a
        // second close has no effect.
        if !self.waiting.is_waiting(&self.root, &id) {
            sink.emit(DriverEvent::ChildApprovalClosed { request: id });
        }
        Some(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_core::BackgroundStatus;
    use harw_extension_api::{ToolCall, ToolName};
    use std::time::Duration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<DriverEvent>>);

    impl EventSink for Recorder {
        fn emit(&self, event: DriverEvent) {
            if let Ok(mut events) = self.0.lock() {
                events.push(event);
            }
        }
    }

    impl Recorder {
        fn count(&self, matching: impl Fn(&DriverEvent) -> bool) -> usize {
            self.0
                .lock()
                .map_or(0, |events| events.iter().filter(|event| matching(event)).count())
        }

        fn ready(&self) -> usize {
            self.count(|event| matches!(event, DriverEvent::BackgroundResultsReady))
        }

        fn closed(&self) -> usize {
            self.count(|event| matches!(event, DriverEvent::ChildApprovalClosed { .. }))
        }

        fn requested(&self) -> TestResult<ApprovalRequest> {
            self.0
                .lock()
                .map_err(|_| "poisoned")?
                .iter()
                .find_map(|event| match event {
                    DriverEvent::ChildApprovalRequested(request) => Some(request.clone()),
                    _ => None,
                })
                .ok_or_else(|| "no approval was shown".into())
        }
    }

    async fn until(done: impl Fn() -> bool) -> TestResult {
        for _ in 0..200 {
            if done() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("timed out".into())
    }

    fn broker(root: &SessionId, dir: &std::path::Path) -> HostedApprovalBroker {
        HostedApprovalBroker {
            root: root.clone(),
            actor: ApprovalActor::Operator {
                id: "phone:owner".to_owned(),
            },
            store: ApprovalStore::new(dir),
            sink: LiveSink::default(),
            waiting: Arc::default(),
        }
    }

    fn ask(tool: &str) -> ChildApprovalRequest {
        ChildApprovalRequest {
            child: SessionId::new(),
            role: "worker".to_owned(),
            tree_path: vec!["worker".to_owned()],
            call: ToolCall {
                id: ToolCallId::new(),
                name: ToolName::new(tool),
                arguments: serde_json::json!({"path": "a.txt"}),
            },
            timeout: Duration::from_secs(60),
            reason: None,
        }
    }

    fn bind(broker: &HostedApprovalBroker) -> TestResult<Arc<Recorder>> {
        let sink = Arc::new(Recorder::default());
        *broker.sink.lock().map_err(|_| "poisoned")? = Some(Arc::clone(&sink) as _);
        Ok(sink)
    }

    #[tokio::test]
    async fn an_approval_is_recorded_shown_and_answered_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let root = SessionId::new();
        let broker = broker(&root, dir.path());
        let sink = bind(&broker)?;
        let answer = broker.submit(ask("fs.write")).ok_or("refused")?;

        let shown = sink.requested()?;
        assert!(shown.summary.starts_with("worker ("), "{}", shown.summary);
        assert!(shown.timeout_at > shown.requested_at);
        let row = ItemId::from_str(shown.id.as_str());
        assert_eq!(broker.store.pending(&root, &row)?.actor, broker.actor);
        assert!(broker.store.is_hosted_turn(&root, &row)?);

        let waiting = &broker.waiting;
        let resolve = |root: &SessionId| {
            waiting.resolve(root, &shown.id, ReviewDecision::Approved, None)
        };
        let stranger = SessionId::new();
        assert!(!waiting.is_waiting(&stranger, &shown.id));
        assert!(!resolve(&stranger));
        assert!(waiting.is_waiting(&root, &shown.id));
        assert!(resolve(&root));
        assert!(!resolve(&root));
        assert_eq!(answer.await?, ChildApprovalAnswer::Approve);
        assert!(!waiting.is_waiting(&root, &shown.id));
        Ok(())
    }

    #[tokio::test]
    async fn a_question_and_a_request_without_a_sink_are_refused() -> TestResult {
        let dir = tempfile::tempdir()?;
        let broker = broker(&SessionId::new(), dir.path());
        assert!(broker.submit(ask("fs.write")).is_none());
        let sink = bind(&broker)?;
        assert!(broker.submit(ask("ask_user")).is_none());
        assert_eq!(sink.count(|_| true), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_child_that_stops_waiting_closes_its_request() -> TestResult {
        let dir = tempfile::tempdir()?;
        let root = SessionId::new();
        let broker = broker(&root, dir.path());
        let sink = bind(&broker)?;
        let answer = broker.submit(ask("fs.write")).ok_or("refused")?;
        let shown = sink.requested()?;
        drop(answer);
        until(|| sink.closed() == 1).await?;
        assert!(!broker.waiting.is_waiting(&root, &shown.id));
        assert!(
            !broker
                .waiting
                .resolve(&root, &shown.id, ReviewDecision::Approved, None)
        );
        Ok(())
    }

    #[tokio::test]
    async fn every_result_is_reported_once_also_from_before_the_sink() -> TestResult {
        let background = Arc::new(BackgroundChildren::default());
        let comms = Arc::new(ChildComms::default());
        let root = SessionId::new();
        let link = Arc::new(ChildLink::default());
        let finish = || {
            let child = SessionId::new();
            background.register(&child, &root, "explorer", None);
            background.finish(&child, BackgroundStatus::Completed, "found it".to_owned())
        };
        assert!(finish().is_some());
        let watcher = tokio::spawn(watch_results(
            Arc::clone(&background),
            Arc::clone(&comms),
            Arc::default(),
            root.clone(),
            Arc::clone(&link),
        ));
        tokio::time::sleep(Duration::from_millis(30)).await;

        let sink = Arc::new(Recorder::default());
        link.bind(Arc::clone(&sink) as _);
        until(|| sink.ready() == 1).await?;
        assert!(finish().is_some());
        until(|| sink.ready() == 2).await?;

        // A message wakes nobody who was not registered before.
        let child = SessionId::new();
        comms.open_journal(&child, &root, "explorer", None);
        comms.post_info(
            &child,
            &root,
            "explorer",
            "half way",
            std::time::Instant::now(),
        )?;
        until(|| sink.ready() == 3).await?;

        // Another leg of the same session reports nothing again.
        link.bind(Arc::clone(&sink) as _);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(sink.ready(), 3);
        watcher.abort();
        Ok(())
    }
}
