use super::*;

fn approval(id: &str) -> ApprovalRequest {
    let now = jiff::Timestamp::now();
    ApprovalRequest {
        id: ApprovalId::from_str(id),
        work_id: harw_types::WorkId::new(),
        kind: ApprovalKind::Exec {
            turn_id: harw_types::TurnId::new(),
            command: vec!["display".into(), "d\x1b[2J\ntext".into()],
            cwd: "fixture".into(),
            reasoning: None,
        },
        summary: "Review the request".into(),
        risk: harw_types::RiskLevel::Medium,
        requested_at: now,
        timeout_at: ApprovalRequest::default_timeout_at(now),
        decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
    }
}

fn visit<'a>(fake: &Arc<Fake>, out: &'a mut Vec<u8>) -> View<'a> {
    View {
        port: fake.clone(),
        session: SessionId::from_str("saved-chat"),
        head: Cursor::default(),
        replay_cursor: Cursor::default(),
        host_epoch: 1,
        can_steer: true,
        can_approve: true,
        roster: ApprovalRoster::Ready,
        pending: PendingApprovalsV1::default(),
        notices: RecentNotices::new(),
        keys: harw_session_client::IdempotencyKeys::new("attach"),
        #[cfg(all(unix, feature = "onion-operator-command"))]
        commands: None,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        command_cursor: LineCursor::default(),
        out,
    }
}

fn receive(view: &mut View<'_>, request: ApprovalRequest) {
    let frame = FrameEnvelope {
        session_id: view.session.clone(),
        cursor: view.replay_cursor,
        frame: SessionFrame::ApprovalRequested(request),
    };
    assert!(matches!(view.on_frame(&frame), Ok(Flow::Continue)));
}

#[tokio::test]
async fn replay_controls_cannot_advance_history_or_open_an_incomplete_roster() {
    let fake = Arc::new(Fake::default());
    let mut out = Vec::new();
    let mut view = visit(&fake, &mut out);
    view.roster = ApprovalRoster::Loading;
    let mut frame = FrameEnvelope {
        session_id: view.session.clone(),
        cursor: Cursor {
            generation: 1,
            durable: 12,
            live: 3,
        },
        frame: SessionFrame::ApprovalRequested(approval("queued")),
    };
    assert!(matches!(view.on_frame(&frame), Ok(Flow::Continue)));
    assert!(view.pending.is_empty());
    frame.cursor.generation = view.head.generation;
    assert!(matches!(view.on_frame(&frame), Ok(Flow::Continue)));
    assert_eq!(view.pending.len(), 1);
    assert_eq!(view.replay_cursor, Cursor::default());
    assert!(matches!(view.on_input("/approve queued").await, Ok(false)));
    frame.frame = SessionFrame::Session(SessionEvent::SessionError {
        session_id: view.session.clone(),
        message: harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE.into(),
        retryable: true,
    });
    assert!(matches!(view.on_frame(&frame), Ok(Flow::Continue)));
    assert_eq!(view.replay_cursor, Cursor::default());
    frame.frame = SessionFrame::Presence {
        attached: Vec::new(),
    };
    assert!(matches!(view.on_frame(&frame), Ok(Flow::Continue)));
    assert!(matches!(view.on_input("/approve queued").await, Ok(false)));
    assert!(fake.responds.lock().is_ok_and(|calls| calls.is_empty()));
}

#[tokio::test]
async fn approvals_from_a_saved_chat_require_an_unambiguous_offered_action() {
    let fake = Arc::new(Fake::default());
    let mut out = Vec::new();
    let mut view = visit(&fake, &mut out);
    let first = approval("review-a");
    receive(&mut view, first.clone());
    receive(&mut view, first.clone());
    receive(&mut view, approval("review-b"));
    assert_eq!(view.pending.len(), 2);
    for command in [
        "/approve",
        "/once review-a",
        "/reject review",
        "/approve review-a other",
    ] {
        assert!(matches!(view.on_input(command).await, Ok(false)));
    }
    assert!(fake.responds.lock().is_ok_and(|calls| calls.is_empty()));
    assert!(matches!(
        view.on_input("/approve review-a").await,
        Ok(false)
    ));
    assert!(fake.responds.lock().is_ok_and(|calls| {
        calls.len() == 1
            && calls[0].request_id == first.id
            && calls[0].decision == ReviewDecision::Approved
    }));
    assert_eq!(view.pending.len(), 1);
    let text = String::from_utf8_lossy(&out);
    assert!(!text.contains("\x1b[2J"));
    assert_eq!(text.matches("? approval review-a ").count(), 1);
    assert!(text.contains("multiple pending requests"));
}

#[tokio::test]
async fn conflicting_replay_and_expired_rows_cannot_issue_decisions() {
    let fake = Arc::new(Fake::default());
    let mut out = Vec::new();
    let mut view = visit(&fake, &mut out);
    let first = approval("review-a");
    receive(&mut view, first.clone());
    receive(
        &mut view,
        ApprovalRequest {
            summary: "changed".into(),
            ..first.clone()
        },
    );
    receive(&mut view, first);
    receive(
        &mut view,
        ApprovalRequest {
            timeout_at: jiff::Timestamp::UNIX_EPOCH,
            ..approval("old")
        },
    );
    assert!(matches!(
        view.on_input("/approve review-a").await,
        Ok(false)
    ));
    assert!(matches!(view.on_input("/reject old").await, Ok(false)));
    assert!(view.pending.observe(
        ApprovalRequest {
            timeout_at: jiff::Timestamp::UNIX_EPOCH,
            ..approval("late")
        },
        jiff::Timestamp::MIN,
    ));
    assert!(matches!(view.on_input("/approve late").await, Ok(false)));
    assert!(fake.responds.lock().is_ok_and(|calls| calls.is_empty()));
    assert!(String::from_utf8_lossy(&out).contains("conflicting request"));
}

#[tokio::test]
async fn application_refusals_keep_the_same_chat_open_and_never_resubmit() {
    for error in [
        PortError::Busy("busy".into()),
        PortError::NotFound,
        PortError::Denied("no".into()),
    ] {
        let lost = matches!(error, PortError::NotFound);
        let fake = Arc::new(Fake {
            respond_error: Some(error),
            ..Fake::default()
        });
        let mut out = Vec::new();
        let mut view = visit(&fake, &mut out);
        receive(&mut view, approval("review-a"));
        assert!(matches!(
            view.on_input("/approve review-a").await,
            Ok(false)
        ));
        assert_eq!(view.pending.is_empty(), lost);
        assert!(matches!(view.on_input("/help").await, Ok(false)));
        assert!(fake.responds.lock().is_ok_and(|calls| calls.len() == 1));
        assert!(fake.attaches.lock().is_ok_and(|calls| calls.is_empty()));
    }
}
