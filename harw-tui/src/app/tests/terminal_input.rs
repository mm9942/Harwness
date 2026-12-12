//! Exercise ChatApp's real event loops in an isolated pseudo-terminal.

use std::{future::Future, pin::Pin, task::Poll};

use crossterm::event::Event;
use harw_session_remote::terminal::TerminalSize;
use tokio::sync::{mpsc, oneshot};

use super::*;

struct UnusedTerminalSource;

impl remote_terminal::TerminalConnectionFactory for UnusedTerminalSource {
    fn select<'a>(
        &'a self,
        _: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Box<dyn remote_terminal::TerminalSource>, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { Err("the routing fixture opens no remote socket".into()) })
    }

    fn open_receipts(
        &self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<remote_terminal::SavedTerminalOpen>, String>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async { Err("the routing fixture opens no receipt store".into()) })
    }

    fn recover_open<'a>(
        &'a self,
        _: &'a str,
    ) -> Pin<
        Box<dyn Future<Output = Result<remote_terminal::TerminalOpenLookup, String>> + Send + 'a>,
    > {
        Box::pin(async { Err("the routing fixture cannot recover a terminal".into()) })
    }
}

fn install_workspace(app: &mut ChatApp) -> remote_terminal::Capture {
    let (wake, _) = crate::frame_requester::frame_channel();
    let workspace = remote_terminal::Workspace::new(
        Arc::new(UnusedTerminalSource),
        tokio::runtime::Handle::current(),
        wake,
    );
    let capture = workspace.capture();
    app.terminal_workspace = Some(RefCell::new(workspace));
    capture
}

fn toggle_event() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT))
}

fn chat_input(capture: &remote_terminal::Capture, input: Event) -> TestResult<QueuedTuiEvent> {
    let (event, generation) = capture
        .route(input)
        .ok_or(TestError::Missing("captured chat input"))?;
    let event = crate::tui_event::from_crossterm(event)
        .ok_or(TestError::Missing("supported chat input"))?;
    Ok(QueuedTuiEvent {
        captured_at: None,
        event,
        generation: Some(generation),
    })
}

fn workspace(app: &ChatApp) -> TestResult<&RefCell<remote_terminal::Workspace>> {
    app.terminal_workspace
        .as_ref()
        .ok_or(TestError::Missing("remote terminal workspace"))
}

struct HoldModel(Mutex<Option<oneshot::Receiver<()>>>);

impl ModelProvider for HoldModel {
    fn respond(&self, _: ModelRequest) -> ModelFuture<'_> {
        let signal = self.0.lock().ok().and_then(|mut slot| slot.take());
        Box::pin(async move {
            if let Some(signal) = signal {
                let _ = signal.await;
            }
            Ok(ModelResponse::text("done"))
        })
    }
}

async fn process_ready_inputs<F: Future>(mut drive: Pin<&mut F>) {
    std::future::poll_fn(|cx| {
        assert!(
            drive.as_mut().poll(cx).is_pending(),
            "fixture turn ended too soon"
        );
        Poll::Ready(())
    })
    .await;
}

async fn check_busy_input(
    mut app: ChatApp,
    prepare: impl FnOnce(
        &ChatApp,
        &remote_terminal::Capture,
        &mut TerminalGuard,
        &Spinner,
    ) -> TestResult<Vec<QueuedTuiEvent>>,
    terminal_visible: bool,
) -> TestResult {
    let capture = install_workspace(&mut app);
    let mut spinner = Spinner::new();
    let mut guard = TerminalGuard::enter().map_err(ctx("enter the fixture PTY"))?;
    let inputs = prepare(&app, &capture, &mut guard, &spinner)?;
    let (handler, mut approvals) = TuiApprovalHandler::new();
    let driver = ApprovalDriver::new(Arc::clone(&handler));
    let sandbox = test_sandbox()?;
    let session = approval_test_session(&handler, &Arc::new(AtomicUsize::new(0)), &sandbox);
    let (release_model, wait_model) = oneshot::channel();
    let mut gateway = crate::gateway::LocalGateway::new(
        session,
        Box::new(InMemoryStateStore::new()),
        Box::new(HoldModel(Mutex::new(Some(wait_model)))),
    );
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    for input in inputs {
        input_tx.send(input).map_err(ctx("queue captured input"))?;
    }
    let (_permit_tx, mut permits) = mpsc::unbounded_channel();
    let (_turn_tx, mut turns) = mpsc::unbounded_channel();
    let mut state = TurnEventState::default();

    {
        let drive = drive_turn_animated(
            &mut guard,
            &mut app,
            &mut spinner,
            &mut gateway,
            TurnInput::user("fixture"),
            &driver,
            &mut approvals,
            &mut permits,
            &mut input_rx,
            &mut turns,
            &mut state,
        );
        tokio::pin!(drive);
        process_ready_inputs(drive.as_mut()).await;
        release_model
            .send(())
            .map_err(|()| TestError::Missing("model still in progress"))?;
        tokio::time::timeout(Duration::from_secs(5), drive)
            .await
            .map_err(ctx("busy entrypoint timeout"))?
            .map_err(ctx("busy entrypoint"))?;
    }

    assert!(
        app.input.text().is_empty(),
        "a captured stale key reached the busy composer"
    );
    assert_eq!(
        workspace(&app)?.borrow().visible(),
        terminal_visible,
        "busy Alt+T must switch focus"
    );
    Ok(())
}

#[ignore = "run the test binary inside a disposable pseudo-terminal"]
#[tokio::test]
async fn busy_alt_t_opens_the_terminal_and_drops_queued_chat_input() -> TestResult {
    check_busy_input(
        test_chat_app()?,
        |_, capture, _, _| {
            Ok(vec![
                chat_input(capture, toggle_event())?,
                chat_input(capture, Event::Paste("draft from old focus".into()))?,
            ])
        },
        true,
    )
    .await
}

#[ignore = "run the test binary inside a disposable pseudo-terminal"]
#[tokio::test]
async fn busy_terminal_pump_cannot_restore_an_old_chat_input() -> TestResult {
    check_busy_input(
        test_chat_app()?,
        |app, capture, guard, spinner| {
            let stale = chat_input(capture, Event::Paste("draft from old focus".into()))?;
            workspace(app)?.borrow_mut().toggle();
            draw_viewport(guard, app, spinner, None).map_err(ctx("display terminal focus"))?;
            assert!(capture.route(toggle_event()).is_none());
            Ok(vec![stale])
        },
        false,
    )
    .await
}

#[ignore = "run the test binary inside a disposable pseudo-terminal"]
#[tokio::test]
async fn paused_modal_cannot_receive_input_captured_before_terminal_focus() -> TestResult {
    let mut app = test_chat_app()?;
    let capture = install_workspace(&mut app);
    let paste = chat_input(&capture, Event::Paste("synthetic stale passphrase".into()))?;
    let enter = chat_input(
        &capture,
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )?;
    let mut spinner = Spinner::new();
    let mut guard = TerminalGuard::enter().map_err(ctx("enter the fixture PTY"))?;
    workspace(&app)?.borrow_mut().toggle();
    draw_viewport(&mut guard, &app, &spinner, None).map_err(ctx("display terminal focus"))?;

    // A real Sudo dialog receives the pause loop's events before its tool
    // approval dialog. The test only owns an in-memory prompt and reply.
    let (prompt, _answer) = harw_tool_shell::SudoPrompt::new(
        "tty-fixture".into(),
        "fixture-worker".into(),
        vec!["fixture".into()],
        PathBuf::from("/workspace"),
        "synthetic input routing fixture".into(),
        false,
    );
    let armed = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .ok_or(TestError::Missing("armed prompt timestamp"))?;
    assert!(app.sudo.open(prompt, armed).is_none());
    let (handler, mut approvals) = TuiApprovalHandler::new();
    let driver = ApprovalDriver::new(Arc::clone(&handler));
    let sandbox = test_sandbox()?;
    let mut session = approval_test_session(&handler, &Arc::new(AtomicUsize::new(0)), &sandbox);
    let model = ScriptedModel::new(vec![ScriptedModel::tool_response(
        APPROVAL_TEST_TOOL,
        json!({"path":"fixture.txt"}),
    )]);
    let store = InMemoryStateStore::new();
    let outcome = run_turn(&mut session, &model, &store, TurnInput::user("fixture"))
        .await
        .map_err(ctx("pause a real tool turn"))?;
    assert!(matches!(outcome, TurnOutcome::AwaitingApproval { .. }));
    let mut gateway = crate::gateway::LocalGateway::new(session, Box::new(store), Box::new(model));
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    input_tx.send(paste).map_err(ctx("queue stale paste"))?;
    input_tx.send(enter).map_err(ctx("queue stale enter"))?;
    let (_permit_tx, mut permits) = mpsc::unbounded_channel();
    let (_turn_tx, mut turns) = mpsc::unbounded_channel();
    let mut state = TurnEventState::default();
    {
        let drive = drive_pauses_to_completion(
            &mut guard,
            &mut app,
            &mut spinner,
            &mut gateway,
            outcome,
            &driver,
            &mut approvals,
            &mut permits,
            &mut input_rx,
            &mut turns,
            &mut state,
        );
        tokio::pin!(drive);
        process_ready_inputs(drive.as_mut()).await;
    }
    assert!(
        app.sudo.is_open(),
        "stale chat input answered the paused Sudo modal"
    );
    assert!(
        !workspace(&app)?.borrow().visible(),
        "the active chat modal needs to be visible"
    );
    assert!(app.input.text().is_empty());
    Ok(())
}
