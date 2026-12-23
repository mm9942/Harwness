//! Tests von [`HostLink`]: reine Auswertung der Frames und Quittungen, dazu
//! der echte lokale Zugang des Sitzungs-Hosts.

use std::collections::VecDeque;

use harw_protocol::session_wire::CreateParams;
use harw_protocol::{ApprovalKind, Cursor, FrameEnvelope, PortFuture};
use harw_session_host::driver::{
    CancelSignal, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver, TurnInput,
    TurnOutcome,
};
use harw_types::{RiskLevel, TurnId, WorkId};

use super::*;
use crate::test_support::{TestError, TestResult, ctx};

fn at(second: i64) -> Timestamp {
    Timestamp::constant(second, 0)
}

fn request(id: &str, tool: &str) -> ApprovalRequest {
    ApprovalRequest {
        id: ApprovalId::from_str(id),
        work_id: WorkId::from_str("work-1"),
        kind: ApprovalKind::DynamicTool {
            turn_id: TurnId::from_str("turn-1"),
            tool_name: tool.to_owned(),
            arguments: serde_json::json!({}),
        },
        summary: "Darf das laufen?".to_owned(),
        risk: RiskLevel::Medium,
        requested_at: at(100),
        timeout_at: at(400),
        decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
    }
}

fn answer(decision: ReviewDecision, comment: Option<&str>) -> HostAnswer {
    HostAnswer {
        session: SessionId::from_str("chat-1"),
        request: ItemId::from_str("approval-1"),
        decision,
        comment: comment.map(str::to_owned),
    }
}

/// Liefert feste Frames und endet dann.
struct Frames(VecDeque<SessionFrame>);

impl FrameSource for Frames {
    fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
        let frame = self.0.pop_front().map(|frame| FrameEnvelope {
            session_id: SessionId::from_str("chat-1"),
            cursor: Cursor {
                generation: 1,
                durable: 0,
                live: 0,
            },
            frame,
        });
        Box::pin(std::future::ready(Ok(frame)))
    }
}

async fn replayed(frames: Vec<SessionFrame>) -> Replay {
    Replay::read(&mut Frames(frames.into())).await
}

fn presence() -> SessionFrame {
    SessionFrame::Presence {
        attached: Vec::new(),
    }
}

fn open_ids(replay: &Replay) -> Vec<&str> {
    replay.open.iter().map(|open| open.id.as_str()).collect()
}

#[tokio::test]
async fn replay_collects_open_requests_until_presence() {
    let replay = replayed(vec![
        SessionFrame::Heartbeat,
        SessionFrame::ApprovalRequested(request("approval-1", "exec")),
        SessionFrame::ApprovalRequested(request("approval-2", "exec")),
        SessionFrame::ApprovalRequested(request("approval-2", "exec")),
        SessionFrame::ApprovalResolved {
            request_id: ApprovalId::from_str("approval-1"),
            decision: ReviewDecision::Approved,
            by: "someone".to_owned(),
        },
        presence(),
        SessionFrame::ApprovalRequested(request("later", "exec")),
    ])
    .await;
    assert_eq!(open_ids(&replay), ["approval-2"]);
    assert!(!replay.incomplete);
    // Beantwortet heißt: der Host hielt sie. Kein Rückfall auf den Speicher.
    assert!(matches!(
        replay.find(&ApprovalId::from_str("approval-1")),
        Err(HostLinkError::Closed)
    ));
}

#[tokio::test]
async fn a_cut_replay_is_incomplete_and_never_proves_absence() {
    let notice = SessionFrame::Session(SessionEvent::SessionError {
        session_id: SessionId::from_str("chat-1"),
        message: APPROVAL_REPLAY_INCOMPLETE_NOTICE.to_owned(),
        retryable: true,
    });
    let head = Cursor {
        generation: 1,
        durable: 0,
        live: 0,
    };
    let lagged = SessionFrame::Lagged { resume_from: head };
    for ending in [vec![notice, presence()], vec![lagged], Vec::new()] {
        let mut frames = vec![SessionFrame::ApprovalRequested(request(
            "approval-1",
            "exec",
        ))];
        frames.extend(ending);
        let replay = replayed(frames).await;
        assert_eq!(open_ids(&replay), ["approval-1"]);
        assert!(replay.incomplete);
        assert!(matches!(
            replay.find(&ApprovalId::from_str("approval-2")),
            Err(HostLinkError::Unavailable)
        ));
    }
    let complete = replayed(vec![presence()]).await;
    assert!(matches!(
        complete.find(&ApprovalId::from_str("approval-2")),
        Ok(None)
    ));
}

/// Eine Frage lässt sich hier nur ablehnen.
#[test]
fn questions_offer_only_rejection() {
    let session = SessionId::from_str("chat-1");
    let actor = ApprovalActor::Operator {
        id: "uid:1000".to_owned(),
    };
    let question = pending_request(&session, &actor, request("approval-1", "ask_user"));
    assert!(question.question);
    assert_eq!(question.decisions, [ReviewDecision::Rejected]);
    assert_eq!(question.call_id, "work-1");
    assert_eq!(question.expires_at, at(400));
    let tool = pending_request(&session, &actor, request("approval-1", "exec"));
    assert!(!tool.question);
    assert_eq!(
        tool.decisions,
        [ReviewDecision::Approved, ReviewDecision::Rejected]
    );
}

#[test]
fn an_answer_is_checked_before_it_is_sent() {
    let tool = request("approval-1", "exec");
    let question = request("approval-1", "ask_user");
    let approve = answer(ReviewDecision::Approved, Some("ok"));
    assert_eq!(check_answer(&tool, &approve, at(200)), Ok(()));
    assert_eq!(
        check_answer(&tool, &approve, at(400)),
        Err(HostLinkError::Closed)
    );
    assert_eq!(
        check_answer(&question, &approve, at(200)),
        Err(HostLinkError::Refused)
    );
    let once = answer(ReviewDecision::ApprovedOnce, None);
    assert_eq!(
        check_answer(&tool, &once, at(200)),
        Err(HostLinkError::Refused)
    );
    let forged = answer(ReviewDecision::Rejected, Some(APPROVAL_TIMEOUT_REASON));
    assert_eq!(
        check_answer(&tool, &forged, at(200)),
        Err(HostLinkError::Refused)
    );
}

/// Nur eine lesbare Quittung ist sicher; alles andere bleibt unklar.
#[test]
fn receipts_keep_closed_refused_and_uncertain_apart() {
    let text = || "detail".to_owned();
    assert_eq!(
        answer_outcome(Ok(RespondResult::Resolved)),
        Ok(HostAnswerOutcome::Resolved {
            actor: ApprovalActor::Operator {
                id: format!("uid:{}", own_uid()),
            },
        })
    );
    for closed in [
        Ok(RespondResult::AlreadyResolved { by: text() }),
        Ok(RespondResult::Expired),
        Err(PortError::NotFound),
    ] {
        assert_eq!(answer_outcome(closed), Err(HostLinkError::Closed));
    }
    for refused in [
        Ok(RespondResult::Denied { reason: text() }),
        Err(PortError::Denied(text())),
        Err(PortError::Busy(text())),
        Err(PortError::Revoked),
    ] {
        assert_eq!(answer_outcome(refused), Err(HostLinkError::Refused));
    }
    for uncertain in [PortError::Transport(text()), PortError::Protocol(text())] {
        assert_eq!(
            answer_outcome(Err(uncertain)),
            Err(HostLinkError::Uncertain)
        );
    }
}

/// Fremde Chats fallen weg, bevor etwas gezählt wird; wartende stehen vorn.
#[test]
fn chats_are_filtered_by_tenant_and_ordered_by_need() {
    let chat = |id: &str, tenant: &str, state: HostedState, updated: i64| SessionSummary {
        session_id: SessionId::from_str(id),
        title: None,
        tenant: Some(TenantId::from_str(tenant)),
        state,
        attached: 0,
        updated_at: at(updated),
        model: None,
    };
    let chats = vec![
        chat("idle-old", "a", HostedState::Idle, 1),
        chat("idle-new", "a", HostedState::Failed, 9),
        chat("foreign", "b", HostedState::WaitingForApproval, 9),
        chat("running", "a", HostedState::Queued { depth: 1 }, 2),
        chat("waiting", "a", HostedState::WaitingForApproval, 1),
    ];
    let tenant = TenantId::from_str("a");
    let visible = visible_chats(chats.clone(), Some(&tenant));
    let ids: Vec<&str> = visible
        .iter()
        .map(|chat| chat.session_id.as_str())
        .collect();
    assert_eq!(ids, ["waiting", "running", "idle-new", "idle-old"]);
    assert_eq!(visible_chats(chats, None).len(), 5);
    let words: Vec<String> = visible
        .into_iter()
        .map(|chat| hosted_chat(chat).state)
        .collect();
    assert_eq!(words, ["waiting_for_approval", "queued", "failed", "idle"]);
}

#[tokio::test]
async fn a_missing_socket_means_no_host() -> TestResult {
    let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let link = HostLink::with_socket(dir.path().join("session.sock"));
    assert_eq!(
        link.pending_approvals(None).await,
        Err(HostLinkError::NoHost)
    );
    assert_eq!(
        link.answer_approval(None, answer(ReviewDecision::Rejected, None))
            .await,
        Err(HostLinkError::NoHost)
    );
    assert!(matches!(
        link.agents(None, None, None).await,
        Err(HostLinkError::NoHost)
    ));
    Ok(())
}

/// Wer annimmt und schweigt, ist kein fehlender Host und keine leere Liste.
#[tokio::test(start_paused = true)]
async fn a_silent_socket_is_unavailable() -> TestResult {
    let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let socket = dir.path().join("session.sock");
    let _listener = tokio::net::UnixListener::bind(&socket).map_err(ctx("bind"))?;
    let link = HostLink::with_socket(socket);
    assert_eq!(
        link.pending_approvals(None).await,
        Err(HostLinkError::Unavailable)
    );
    assert_eq!(
        link.answer_approval(None, answer(ReviewDecision::Rejected, None))
            .await,
        Err(HostLinkError::Unavailable)
    );
    Ok(())
}

/// Treiber ohne Wirkung.
struct IdleDriver;

impl TurnDriver for IdleDriver {
    fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }
    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }
    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

/// Gegen den echten lokalen Zugang: erst leer, dann ein Chat ohne Anfragen und
/// ohne angebotenen Graph.
#[tokio::test]
async fn the_real_local_ingress_answers() -> TestResult {
    let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let config = SessionServeConfig::for_profile(dir.path(), dir.path(), dir.path(), None, None);
    let ingress = crate::session_serve::start_with_driver(&config, Arc::new(IdleDriver))
        .await
        .map_err(ctx("start ingress"))?;
    let link = HostLink::with_socket(ingress.socket().to_path_buf());

    let empty = link
        .pending_approvals(None)
        .await
        .map_err(ctx("read an empty host"))?;
    assert_eq!(empty, HostPending::default());

    let port = RemotePort::new(
        harw_session_remote::connect_unix(
            ingress.socket().to_path_buf(),
            ConnectOptions::new("test"),
        )
        .await
        .map_err(ctx("connect"))?,
    );
    let chat = port
        .create(CreateParams::default())
        .await
        .map_err(ctx("create a chat"))?
        .session_id;

    let read = link
        .pending_approvals(None)
        .await
        .map_err(ctx("read one chat"))?;
    assert_eq!(read, HostPending::default());

    let agents = link
        .agents(None, Some(chat.clone()), None)
        .await
        .map_err(ctx("read agents"))?;
    assert_eq!(agents.chats.len(), 1);
    assert!(!agents.chats_truncated);
    assert!(matches!(agents.graph, Some(HostGraph::Unsupported)));
    assert!(matches!(
        link.agents(None, Some(SessionId::from_str("unknown")), None)
            .await,
        Err(HostLinkError::NotFound)
    ));
    let foreign = Some(TenantId::from_str("tenant-a"));
    assert!(matches!(
        link.agents(foreign.clone(), Some(chat.clone()), None).await,
        Err(HostLinkError::NotFound)
    ));

    // Weder eine unbekannte Anfrage noch ein fremder Chat gehört dem Host.
    let mut unknown = answer(ReviewDecision::Rejected, None);
    unknown.session = chat;
    for tenant in [None, foreign] {
        let outcome = link
            .answer_approval(tenant, unknown.clone())
            .await
            .map_err(ctx("look up the request"))?;
        if outcome != HostAnswerOutcome::NotHeld {
            return Err(TestError::Unexpected(format!("{outcome:?}")));
        }
    }
    ingress.shutdown().await;
    Ok(())
}
