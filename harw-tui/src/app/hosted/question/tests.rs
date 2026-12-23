use super::*;
use crate::hosted::Visit;
use crossterm::event::{KeyEvent, KeyModifiers};
use harw_protocol::session_wire::ClientCaps;
use harw_protocol::{ApprovalKind, SessionFrame};
use harw_types::{ApprovalId, RiskLevel, SessionId, TurnId, WorkId};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn request() -> ApprovalRequest {
    let now = jiff::Timestamp::now();
    ApprovalRequest {
        id: ApprovalId::new(),
        work_id: WorkId::new(),
        kind: ApprovalKind::DynamicTool {
            turn_id: TurnId::new(),
            tool_name: "ask_user".into(),
            arguments: serde_json::json!({"questions":[
                {"question":"Choose","options":[{"label":"A"},{"label":"B"}]},
                {"question":"Describe","options":[{"label":"One"},{"label":"Two"}]}
            ]}),
        },
        requested_at: now,
        timeout_at: ApprovalRequest::default_timeout_at(now),
        summary: "Two questions".into(),
        risk: RiskLevel::Medium,
        decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
    }
}

fn key(code: KeyCode) -> TuiEvent {
    TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn typed_selection_and_private_text_never_submit_as_a_chat_message() -> TestResult {
    let mut view = View::new("source".into(), Visit::new());
    view.caps = ClientCaps::OPERATE;
    let mut app = ChatApp::hosted(SessionId::new(), view.title());
    app.interaction.input.insert_str("unsent draft");
    let request = request();
    view.frame(&mut app, SessionFrame::ApprovalRequested(request.clone()));
    view.frame(&mut app, SessionFrame::ApprovalRequested(request.clone()));
    assert_eq!(view.approvals.len(), 1);
    assert!(app.session_ui.plan_ui.is_open());
    assert!(app.approval.pending_approval_dialog.is_none());
    let now = Instant::now() + ASK_ARMING_DELAY;
    let question = view.question.as_mut().ok_or("question")?;
    for event in [
        key(KeyCode::Down),
        key(KeyCode::Enter),
        key(KeyCode::Down),
        key(KeyCode::Down),
        key(KeyCode::Enter),
        TuiEvent::Paste("private".into()),
    ] {
        assert!(matches!(
            question.input(&mut app, &request, event, now),
            Step::Wait(_)
        ));
    }
    let Step::Answer(answer) = question.input(&mut app, &request, key(KeyCode::Enter), now) else {
        return Err("answer missing".into());
    };
    assert_eq!(answer.request_id, request.id);
    assert_eq!(answer.decision, ReviewDecision::Approved);
    let response = ask_user::parse_hosted_answer(
        request.kind.question_arguments().ok_or("arguments")?,
        answer.reason.as_deref().ok_or("answer")?,
    )?;
    assert_eq!(response.answers[0].selected, ["B"]);
    assert_eq!(response.answers[1].other.as_deref(), Some("private"));
    assert_eq!(app.interaction.input.text(), "unsent draft");
    assert!(app.session_ui.export_entries.is_empty());
    assert!(!app.session_ui.plan_ui.is_open());
    Ok(())
}

#[test]
fn reconnect_and_skip_never_answer_a_later_question() -> TestResult {
    let mut view = View::new("source".into(), Visit::new());
    view.caps = ClientCaps::OPERATE;
    let mut app = ChatApp::hosted(SessionId::new(), view.title());
    let first = request();
    let next = request();
    view.queue_approval(&mut app, first.clone());
    view.queue_approval(&mut app, next.clone());
    let question = view.question.as_mut().ok_or("question")?;
    let Step::Answer(skip) = question.input(
        &mut app,
        &first,
        key(KeyCode::Esc),
        Instant::now() + ASK_ARMING_DELAY,
    ) else {
        return Err("skip missing".into());
    };
    assert_eq!(skip.request_id, first.id);
    assert_eq!(skip.decision, ReviewDecision::Rejected);
    assert!(skip.reason.is_none());
    view.remove_approval(&mut app, &first.id);
    assert!(app.session_ui.plan_ui.is_open());
    assert!(view.approval_shown.is_none());
    view.apply(
        &mut app,
        super::super::DriverEvent::Connection("reconnecting"),
    );
    assert!(!app.session_ui.plan_ui.is_open());
    assert!(view.question.is_none() && view.approvals.is_empty());
    view.caps = ClientCaps::OBSERVE;
    view.queue_approval(&mut app, next);
    assert!(!app.session_ui.plan_ui.is_open());
    Ok(())
}
