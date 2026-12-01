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
    let history = app.input.history().len();
    let exported = app.export_entries.len();
    let cells = app.cells_len();
    let (bus, mut events) = harw_event_channel();
    app.input.insert_paste("/command profiles lab");
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    assert!(handle_key(&mut app, enter, &bus));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), selection.recv())
            .await
            .map_err(ctx("select the command alias"))?
            .as_deref(),
        Some("lab"),
    );
    assert!(app.input.is_empty());
    assert!(events.try_recv().is_err());
    assert_eq!(app.input.history().len(), history);
    assert_eq!(app.export_entries.len(), exported);
    assert_eq!(app.cells_len(), cells);
    Ok(())
}

#[tokio::test]
async fn busy_command_uses_the_same_alias_route_without_queueing_a_model_turn() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let mut selection = install(&mut app);
    app.pending_turns.push_back("keep this queued text".into());
    app.input.insert_paste("/command run lab maintenance");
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
    assert_eq!(app.pending_turns.len(), 1);
    assert_eq!(
        app.pending_turns.front().map(String::as_str),
        Some("keep this queued text")
    );
    assert!(app.input.is_empty());
    Ok(())
}

#[tokio::test]
async fn modal_retains_its_keyboard_and_the_command_draft() -> TestResult {
    let mut app = ChatApp::new(Vec::new(), test_sandbox()?, SessionId::new());
    let mut selection = install(&mut app);
    app.input.insert_paste("/command run lab maintenance");
    app.open_session_picker(Vec::new());
    let (bus, mut events) = harw_event_channel();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    let _ = handle_key(&mut app, enter, &bus);
    assert!(selection.try_recv().is_err());
    assert!(events.try_recv().is_err());
    assert_eq!(app.input.text(), "/command run lab maintenance");
    Ok(())
}
