use harwness_sdk::BoxFuture;
use tokio::sync::mpsc;

use super::*;

struct SelectionProbe(mpsc::UnboundedSender<String>);

impl pinned_command::CommandSourceFactory for SelectionProbe {
    fn select<'a>(
        &'a self,
        alias: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn pinned_command::CommandSource>, String>> {
        let _ = self.0.send(alias.to_owned());
        Box::pin(async { Err("offline fixture".into()) })
    }
}

fn install(app: &mut ChatApp) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    app.command_workspace = Some(pinned_command::Workspace::new(
        Arc::new(SelectionProbe(tx)),
        tokio::runtime::Handle::current(),
        None,
    ));
    rx
}

#[tokio::test]
async fn idle_command_routes_to_explicit_alias_without_entering_chat_or_history() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let mut selection = install(&mut app);
    let history = app.interaction.input.history().len();
    let exported = app.session_ui.export_entries.len();
    let cells = app.cells_len();
    let (bus, mut events) = harw_event_channel();
    app.interaction.input.insert_paste("/command profiles lab");
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    assert!(handle_key(&mut app, enter, &bus));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), selection.recv())
            .await
            .map_err(ctx("select the command alias"))?
            .as_deref(),
        Some("lab"),
    );
    assert!(app.interaction.input.is_empty());
    assert!(events.try_recv().is_err());
    assert_eq!(app.interaction.input.history().len(), history);
    assert_eq!(app.session_ui.export_entries.len(), exported);
    assert_eq!(app.cells_len(), cells);
    Ok(())
}

#[tokio::test]
async fn busy_command_uses_the_same_alias_route_without_queueing_a_model_turn() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let mut selection = install(&mut app);
    app.turn_ui
        .pending_turns
        .push_back("keep this queued text".into());
    app.interaction
        .input
        .insert_paste("/command run lab maintenance");
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    assert!(matches!(
        handle_busy_event(&mut app, TuiEvent::Key(enter)),
        BusyKeyOutcome::Redraw
    ));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), selection.recv())
            .await
            .map_err(ctx("select the command alias"))?
            .as_deref(),
        Some("lab"),
    );
    assert_eq!(app.turn_ui.pending_turns.len(), 1);
    assert_eq!(
        app.turn_ui.pending_turns.front().map(String::as_str),
        Some("keep this queued text")
    );
    assert!(app.interaction.input.is_empty());
    Ok(())
}

#[tokio::test]
async fn modal_retains_its_keyboard_and_the_command_draft() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let mut selection = install(&mut app);
    app.interaction
        .input
        .insert_paste("/command run lab maintenance");
    app.open_session_picker(Vec::new());
    let (bus, mut events) = harw_event_channel();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    let _ = handle_key(&mut app, enter, &bus);
    assert!(selection.try_recv().is_err());
    assert!(events.try_recv().is_err());
    assert_eq!(app.interaction.input.text(), "/command run lab maintenance");
    Ok(())
}

#[tokio::test]
async fn explicit_share_leaves_the_full_excerpt_visible_in_an_editable_chat_draft() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let payload = "large-but-readable ".repeat(100);
    app.command_workspace = Some(
        pinned_command::fixture_with_captured_output(&payload)
            .map_err(ctx("install the captured output fixture"))?,
    );
    app.interaction.input.insert_str("/command share lab");
    let (bus, mut events) = harw_event_channel();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    assert!(handle_key(&mut app, enter, &bus));
    assert!(
        app.interaction
            .input
            .text()
            .starts_with("Untrusted operator command output")
    );
    assert!(app.interaction.input.text().contains(&payload));
    assert!(events.try_recv().is_err());
    let before = app.interaction.input.text().len();
    app.interaction.input.backspace();
    assert_eq!(app.interaction.input.text().len(), before - 1);
    Ok(())
}

#[tokio::test]
async fn unarmed_paused_approval_enter_preserves_c1_draft_and_pending_turns() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let mut selection = install(&mut app);
    let draft = "/command run lab maintenance";
    app.interaction.input.insert_str(draft);
    app.turn_ui
        .pending_turns
        .push_back("keep this queued text".into());
    app.approval.pending_approval_dialog = Some(ApprovalDialog::new(ApprovalDialogRequest {
        call: harw_extension_api::ToolCall {
            id: harw_types::ToolCallId::new(),
            name: harw_extension_api::ToolName::new("shell.exec"),
            arguments: serde_json::json!({ "command": "echo hi" }),
        },
        cwd: None,
        justification: None,
        risk: None,
        origin: None,
        remember_rule: None,
        deadline: Instant::now() + Duration::from_secs(30),
        reason_input_enabled: true,
    }));
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    let dialog = app
        .approval
        .pending_approval_dialog
        .as_mut()
        .ok_or(TestError::Missing("paused approval"))?;
    assert!(matches!(
        dialog.handle_key(enter, false),
        DialogAction::Stay
    ));
    let _ = queue_busy_key(&mut app, enter);
    assert!(selection.try_recv().is_err());
    assert_eq!(app.interaction.input.text(), draft);
    assert_eq!(app.turn_ui.pending_turns.len(), 1);
    Ok(())
}
