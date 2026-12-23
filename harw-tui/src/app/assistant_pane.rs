//! The personal Assistant beside the session chat.
//!
//! The pane shows the same view as `harw uia chat` ([`PersonalPane`]). It has
//! its own composer, its own driver and its own channels: nothing typed here
//! can reach the session chat, and no text of the Assistant is written to the
//! chat history, an export, the input history or a log.
//!
//! The TUI has no route to an Assistant of its own. The launcher mounts an
//! [`AssistantConnector`]; without one the pane only explains the setup.
//!
//! [`route`] decides which side gets an input. The focus changes only by the
//! toggle key, a click or `/assistant`, never on its own. While a question of
//! the session chat is open, the pane receives no key, and a key pressed for
//! the pane never answers that question.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::task::AbortHandle;

use super::render::window_border;
use super::{ChatApp, chat_modal_active};
use crate::frame_requester::FrameRequester;
use crate::hosted::personal::{AssistantConnector, PaneEvent, PaneMode, PersonalPane, View, clean};
use crate::i18n::{tr, tr_args};
use crate::keybindings::KeyAction;
use crate::status_line::fit_width;
use crate::style::Theme;
use crate::tui_event::TuiEvent;

/// Wakes the frame loop for the job status and the deadlines of the pane.
const HEARTBEAT: Duration = Duration::from_millis(500);

type Reply = Result<View, String>;

#[derive(Default)]
enum State {
    #[default]
    Closed,
    /// No driver runs; the text explains why.
    Notice(String),
    Live {
        pane: Box<PersonalPane>,
        /// Forwards the replies of the driver and requests frames.
        bridge: AbortHandle,
    },
}

/// State of the pane. The default is closed and without a connection.
#[derive(Default)]
pub(crate) struct AssistantPane {
    connector: Option<Arc<dyn AssistantConnector>>,
    waker: Option<FrameRequester>,
    /// Rendering only has a shared `ChatApp`. No borrow outlives one call.
    state: RefCell<State>,
    focused: bool,
    /// Area of the last frame, for the mouse.
    area: Cell<Option<Rect>>,
}

impl AssistantPane {
    /// Installs the driver source of this client.
    pub(crate) fn mount(&mut self, connector: Arc<dyn AssistantConnector>) {
        self.connector = Some(connector);
    }

    pub(crate) fn set_waker(&mut self, waker: FrameRequester) {
        self.waker = Some(waker);
    }

    pub(crate) fn is_open(&self) -> bool {
        !matches!(*self.state.borrow(), State::Closed)
    }

    pub(crate) fn is_focused(&self) -> bool {
        self.focused
    }

    /// Opens and focuses the pane. An open pane keeps its state.
    pub(crate) fn open(&mut self) {
        self.focused = true;
        if !self.is_open() {
            let state = self.connect().unwrap_or_else(State::Notice);
            self.replace(state);
        }
    }

    fn connect(&self) -> Result<State, String> {
        let connector = self.connector.as_ref().ok_or_else(not_connected)?;
        let runtime = Handle::try_current().map_err(|_| not_connected())?;
        let (commands, driver_commands) = mpsc::channel(1);
        let (driver_views, from_driver) = mpsc::channel(1);
        let (to_pane, replies) = mpsc::channel(1);
        connector.open(driver_commands, driver_views)?;
        let pane = PersonalPane::open(commands, replies, connector.reader())?
            .with_local(connector.local());
        let bridge = runtime
            .spawn(forward(from_driver, to_pane, self.waker.clone()))
            .abort_handle();
        Ok(State::Live {
            pane: Box::new(pane),
            bridge,
        })
    }

    pub(crate) fn focus(&mut self) {
        self.focused = self.is_open();
    }

    pub(crate) fn unfocus(&mut self) {
        self.focused = false;
    }

    /// Ends the driver and discards every private text of the pane.
    pub(crate) fn close(&mut self) {
        self.replace(State::Closed);
        self.focused = false;
        self.area.set(None);
    }

    /// Aborting the bridge closes both channels of the driver.
    fn replace(&mut self, state: State) {
        if let State::Live { bridge, .. } = std::mem::replace(self.state.get_mut(), state) {
            bridge.abort();
        }
    }

    /// Takes over replies and deadlines; returns whether to redraw.
    pub(crate) fn tick(&mut self) -> bool {
        let result = match self.state.get_mut() {
            State::Live { pane, .. } => pane.tick(),
            State::Closed | State::Notice(_) => Ok(false),
        };
        self.settle(result)
    }

    /// Gives one input to the pane; returns whether to redraw.
    pub(crate) fn handle(&mut self, event: PaneEvent) -> bool {
        let result = match self.state.get_mut() {
            State::Closed => Ok(false),
            State::Live { pane, .. } => pane.handle_event(event),
            State::Notice(_) => {
                let reopen = matches!(&event, PaneEvent::Key(key)
                    if key.kind == KeyEventKind::Press
                        && matches!(key.code, KeyCode::Enter | KeyCode::F(5)));
                if reopen {
                    self.replace(State::Closed);
                    self.open();
                }
                Ok(reopen)
            }
        };
        self.settle(result)
    }

    /// A lost driver leaves an explanation, never the last private view.
    fn settle(&mut self, result: Result<bool, String>) -> bool {
        result.unwrap_or_else(|message| {
            self.replace(State::Notice(message));
            true
        })
    }

    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker.schedule_frame();
        }
    }

    /// Whether the pane covered this cell in the last frame.
    pub(crate) fn contains(&self, column: u16, row: u16) -> bool {
        self.area
            .get()
            .is_some_and(|area| area.contains(Position::new(column, row)))
    }

    /// Whether the last frame had room for the pane.
    pub(crate) fn is_drawn(&self) -> bool {
        self.area.get().is_some()
    }

    /// The pane is not part of this frame.
    pub(crate) fn clear_area(&self) {
        self.area.set(None);
    }

    /// Draws the open pane. `modal` says that the session chat waits for an
    /// answer, `toggle` names the key that switches sides.
    pub(crate) fn render(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: Theme,
        modal: bool,
        toggle: &str,
    ) {
        let area = area.intersection(frame.area());
        let mut state = self.state.borrow_mut();
        if area.width < 3 || area.height < 3 || matches!(*state, State::Closed) {
            self.clear_area();
            return;
        }
        self.area.set(Some(area));
        let (name, mode) = match &*state {
            State::Live { pane, .. } => pane.header(),
            State::Closed | State::Notice(_) => (None, PaneMode::Closed),
        };
        let title = name.map_or_else(
            || tr("commands.assistant.title", "Assistant").to_owned(),
            |name| {
                tr_args(
                    "commands.assistant.title_named",
                    "Assistant: {name}",
                    &[("name", name)],
                )
            },
        );
        let mode = mode_label(mode);
        let hint = match (self.focused, modal) {
            (true, true) => tr_args(
                "commands.assistant.modal",
                "Session chat needs an answer · {key}",
                &[("key", toggle)],
            ),
            (true, false) => tr_args(
                "commands.assistant.focus_chat",
                "{key} Session chat · Ctrl+Q Close",
                &[("key", toggle)],
            ),
            (false, false) => tr_args(
                "commands.assistant.focus_pane",
                "{key} or click: Assistant",
                &[("key", toggle)],
            ),
            // The open question comes first; neither key nor click works.
            (false, true) => String::new(),
        };
        // One space on each side inside the corners.
        let room = usize::from(area.width.saturating_sub(4));
        // A long name must not push the mode out of the header.
        let title = fit_width(
            &title,
            room.saturating_sub(crate::status_line::display_width(mode) + 3),
        );
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(window_border(theme, self.focused))
            .title(Line::raw(format!(
                " {} ",
                fit_width(&format!("{title} · {mode}"), room)
            )));
        if !hint.is_empty() {
            block = block.title_bottom(Line::raw(format!(" {} ", fit_width(&hint, room))));
        }
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        match &mut *state {
            State::Live { pane, .. } => pane.render(frame, inner, true),
            State::Notice(message) => {
                let mut lines: Vec<_> = clean(message)
                    .split('\n')
                    .map(|line| Line::raw(line.to_owned()))
                    .collect();
                lines.push(Line::raw(""));
                lines.push(Line::raw(tr(
                    "commands.assistant.reopen",
                    "Enter Reconnect · Ctrl+Q Close",
                )));
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
            State::Closed => {}
        }
    }
}

impl Drop for AssistantPane {
    fn drop(&mut self) {
        self.close();
    }
}

/// Text for a client without any route to an Assistant.
fn not_connected() -> String {
    format!(
        "{}\n\n{}",
        tr(
            "commands.assistant.unsupported",
            "This build has no Assistant connection.",
        ),
        tr(
            "commands.assistant.setup",
            "No Assistant is set up on this device. Pair it with the coordinator using harw attach --pair, then check access with harw uia discover --host ALIAS.",
        )
    )
}

fn mode_label(mode: PaneMode) -> &'static str {
    match mode {
        PaneMode::Waiting => tr("commands.assistant.mode_waiting", "Waiting"),
        PaneMode::Choose => tr("commands.assistant.mode_choose", "Choose"),
        PaneMode::Conversation => tr("commands.assistant.mode_chat", "Conversation"),
        PaneMode::ReadOnly => tr("commands.assistant.mode_read_only", "Read only"),
        PaneMode::View => tr("commands.assistant.mode_view", "Details"),
        PaneMode::Closed => tr("commands.assistant.mode_closed", "Not connected"),
        PaneMode::Local => tr("uia_local.title", "Local conversations"),
    }
}

/// Passes the replies of one driver to the pane. The frame loop sleeps
/// without input, so every reply and a slow clock request a frame.
async fn forward(mut from: Receiver<Reply>, to: Sender<Reply>, waker: Option<FrameRequester>) {
    let wake = || {
        if let Some(waker) = &waker {
            waker.schedule_frame();
        }
    };
    let mut clock = tokio::time::interval(HEARTBEAT);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            reply = from.recv() => {
                let Some(reply) = reply else { break };
                if to.send(reply).await.is_err() {
                    break;
                }
                wake();
            }
            () = to.closed() => break,
            _ = clock.tick() => wake(),
        }
    }
    // The last frame has to find the channel closed.
    drop(to);
    wake();
}

/// A restricted agent may hide `/assistant`; then its key is not taken either.
pub(super) fn hidden(app: &ChatApp) -> bool {
    app.interaction
        .hidden_commands
        .iter()
        .any(|name| name.eq_ignore_ascii_case("assistant"))
}

/// Label of the key that opens the pane or switches sides.
pub(super) fn toggle_label(app: &ChatApp) -> String {
    app.interaction
        .key_bindings
        .chords(KeyAction::ToggleAssistant)
        .first()
        .map_or_else(|| "/assistant".to_owned(), ToString::to_string)
}

/// Decides whether the pane or the session chat gets `event`. `fresh` is
/// `false` for an input the chat recorded earlier: it was typed for the chat
/// and is never given to the pane. A consumed event carries whether the
/// viewport needs a redraw.
pub(super) fn route(app: &mut ChatApp, event: TuiEvent, fresh: bool) -> Result<TuiEvent, bool> {
    let ticked = app.assistant.is_open() && app.assistant.tick();
    let routed = match event {
        // The render loop must see every frame request.
        event @ (TuiEvent::Draw | TuiEvent::Resize(..)) => return Ok(event),
        event if !fresh => Ok(event),
        TuiEvent::Key(key) => route_key(app, key),
        TuiEvent::Paste(text) => {
            if !app.assistant.is_focused() || app.session_ui.overlay.is_some() {
                Ok(TuiEvent::Paste(text))
            } else if chat_modal_active(app) {
                Err(true)
            } else {
                app.session_ui.pending_quit = None;
                Err(app.assistant.handle(PaneEvent::Paste(text)))
            }
        }
        TuiEvent::Mouse(mouse) => route_mouse(app, mouse),
    };
    match routed {
        Ok(event) => {
            if ticked {
                app.assistant.wake();
            }
            Ok(event)
        }
        Err(redraw) => Err(redraw || ticked),
    }
}

fn route_key(app: &mut ChatApp, key: KeyEvent) -> Result<TuiEvent, bool> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    // Cancel, quit and the hard stop always belong to the session.
    if control && matches!(key.code, KeyCode::Char('c' | 'C')) {
        return Ok(TuiEvent::Key(key));
    }
    let modal = chat_modal_active(app);
    let focused = app.assistant.is_focused();
    if app.interaction.key_bindings.action_for(&key) == Some(KeyAction::ToggleAssistant)
        && !hidden(app)
    {
        if key.kind != KeyEventKind::Press || (modal && !focused) {
            return Err(false);
        }
        if focused {
            app.assistant.unfocus();
        } else {
            app.assistant.open();
        }
        changed(app);
        return Err(true);
    }
    if !focused || app.session_ui.overlay.is_some() {
        return Ok(TuiEvent::Key(key));
    }
    if modal {
        return Err(true);
    }
    if control && matches!(key.code, KeyCode::Char('q' | 'Q')) {
        app.assistant.close();
        changed(app);
        return Err(true);
    }
    app.session_ui.pending_quit = None;
    Err(app.assistant.handle(PaneEvent::Key(key)))
}

fn route_mouse(app: &mut ChatApp, mouse: MouseEvent) -> Result<TuiEvent, bool> {
    if app.session_ui.overlay.is_some() {
        return Ok(TuiEvent::Mouse(mouse));
    }
    let press = mouse.kind == MouseEventKind::Down(MouseButton::Left);
    let focused = app.assistant.is_focused();
    if app.assistant.contains(mouse.column, mouse.row) {
        return Err(match mouse.kind {
            MouseEventKind::ScrollUp => app.assistant.handle(PaneEvent::Wheel { up: true }),
            MouseEventKind::ScrollDown => app.assistant.handle(PaneEvent::Wheel { up: false }),
            _ if press && !focused && !chat_modal_active(app) => {
                app.assistant.focus();
                changed(app);
                true
            }
            _ => false,
        });
    }
    if press && focused {
        app.assistant.unfocus();
        changed(app);
        app.assistant.wake();
    }
    Ok(TuiEvent::Mouse(mouse))
}

/// Opening, closing and switching sides move whole windows.
pub(super) fn changed(app: &mut ChatApp) {
    app.session_ui.pending_quit = None;
    app.viewport.full_redraw.set(true);
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Instant;

    use tokio::sync::mpsc::error::TryRecvError;

    use super::super::tests::test_chat_app;
    use super::super::{
        handle_key, render_viewport, route_assistant_command, route_workspace_input,
    };
    use super::*;
    use crate::approval_dialog::{ApprovalDialog, ApprovalDialogRequest};
    use crate::hosted::personal::Command;
    use crate::spinner::Spinner;
    use crate::test_support::{TestError, TestResult, ctx, display_buffer_text};
    use crate::tui_event::QueuedTuiEvent;

    type Driver = (Receiver<Command>, Sender<Reply>);

    /// Keeps the driver ends of the channels; there is no network.
    #[derive(Default)]
    struct Fake(Mutex<Option<Driver>>);

    impl AssistantConnector for Fake {
        fn open(&self, commands: Receiver<Command>, views: Sender<Reply>) -> Result<(), String> {
            let mut slot = self.0.lock().map_err(|_| "lock".to_owned())?;
            *slot = Some((commands, views));
            Ok(())
        }
    }

    impl Fake {
        fn driver(&self) -> TestResult<Driver> {
            self.0
                .lock()
                .map_err(|_| TestError::Missing("driver lock"))?
                .take()
                .ok_or(TestError::Missing("open driver"))
        }
    }

    fn conversation() -> View {
        View {
            title: "Private-Title".to_owned(),
            assistant: Some("Marker-Name".to_owned()),
            rows: vec!["Private-Row".to_owned()],
            submit_review: Some("reviewed-page".to_owned()),
            latest: true,
            ..View::default()
        }
    }

    /// Lets the bridge task run.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> TuiEvent {
        TuiEvent::Key(KeyEvent::new(code, modifiers))
    }

    /// An input the terminal reader just captured.
    fn send(app: &mut ChatApp, event: TuiEvent) -> Result<TuiEvent, bool> {
        let mut input = QueuedTuiEvent::from(event);
        input.captured_at = Some(Instant::now());
        route_workspace_input(app, input)
    }

    fn toggle(app: &mut ChatApp) -> Result<TuiEvent, bool> {
        send(app, key(KeyCode::Char('a'), KeyModifiers::ALT))
    }

    /// Types like the run loop: what the pane leaves goes to the chat.
    fn type_text(app: &mut ChatApp, text: &str) {
        let (bus, _events) = crate::events::harw_event_channel();
        for ch in text.chars() {
            if let Ok(TuiEvent::Key(key)) = send(app, key(KeyCode::Char(ch), KeyModifiers::NONE)) {
                handle_key(app, key, &bus);
            }
        }
    }

    fn screen(app: &ChatApp, width: u16, height: u16) -> TestResult<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .map_err(ctx("test terminal"))?;
        terminal
            .draw(|frame| render_viewport(frame, app, &Spinner::new(), None))
            .map_err(ctx("draw"))?;
        Ok(display_buffer_text(terminal.backend().buffer()))
    }

    /// An app whose pane shows [`conversation`].
    async fn connected() -> TestResult<(ChatApp, Driver)> {
        let fake = Arc::new(Fake::default());
        let mut app = test_chat_app()?;
        app.assistant.mount(fake.clone());
        assert_eq!(toggle(&mut app), Err(true));
        let mut driver = fake.driver()?;
        assert!(matches!(driver.0.try_recv(), Ok(Command::Open)));
        driver
            .1
            .send(Ok(conversation()))
            .await
            .map_err(|_| TestError::Missing("open pane"))?;
        settle().await;
        assert_eq!(send(&mut app, TuiEvent::Draw), Ok(TuiEvent::Draw));
        // The pane accepts keys once it was drawn in a usable size.
        screen(&app, 140, 40)?;
        Ok((app, driver))
    }

    fn approval() -> ApprovalDialog {
        ApprovalDialog::new(ApprovalDialogRequest {
            call: harw_extension_api::ToolCall {
                id: harw_types::ToolCallId::new(),
                name: harw_extension_api::ToolName::new("shell.exec"),
                arguments: serde_json::json!({ "command": "true" }),
            },
            cwd: None,
            justification: None,
            risk: None,
            origin: None,
            remember_rule: None,
            deadline: Instant::now() + Duration::from_secs(300),
            reason_input_enabled: true,
        })
    }

    #[tokio::test]
    async fn without_a_connector_the_pane_explains_the_setup() -> TestResult {
        let mut app = test_chat_app()?;
        assert_eq!(toggle(&mut app), Err(true));
        assert!(app.assistant.is_open() && app.assistant.is_focused());
        let text = screen(&app, 140, 40)?;
        assert!(text.contains("Assistant · Not connected"), "{text}");
        assert!(text.contains("harw attach"), "{text}");
        assert!(text.contains("Enter Reconnect"), "{text}");
        // Everything but the reopen keys is swallowed.
        type_text(&mut app, "x");
        assert!(app.interaction.input.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn typed_keys_reach_only_the_focused_side() -> TestResult {
        let (mut app, mut driver) = connected().await?;
        type_text(&mut app, "for-pane");
        assert!(app.interaction.input.is_empty());
        assert!(screen(&app, 140, 40)?.contains("for-pane"));
        assert_eq!(toggle(&mut app), Err(true));
        assert!(app.assistant.is_open() && !app.assistant.is_focused());
        type_text(&mut app, "for-chat");
        assert_eq!(app.interaction.input.text(), "for-chat");
        assert_eq!(toggle(&mut app), Err(true));
        assert!(app.assistant.is_focused());
        // Submitting sends the pane draft with the reviewed page only.
        assert_eq!(
            send(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
            Err(true)
        );
        assert!(matches!(
            driver.0.try_recv(),
            Ok(Command::Submit { text, review })
                if text.as_str() == "for-pane" && review == "reviewed-page"
        ));
        assert_eq!(app.interaction.input.text(), "for-chat");
        // The name stays in the header while the reply is pending.
        let waiting = screen(&app, 140, 40)?;
        assert!(
            waiting.contains("Assistant: Marker-Name · Waiting"),
            "{waiting}"
        );
        assert!(!waiting.contains("Private-Row"), "{waiting}");
        Ok(())
    }

    #[tokio::test]
    async fn replayed_chat_input_and_ctrl_c_pass_a_focused_pane() -> TestResult {
        let (mut app, _driver) = connected().await?;
        for event in [
            key(KeyCode::Char('x'), KeyModifiers::NONE),
            key(KeyCode::Char('a'), KeyModifiers::ALT),
        ] {
            assert_eq!(
                route_workspace_input(&mut app, event.clone().into()),
                Ok(event)
            );
        }
        assert!(app.assistant.is_focused());
        let cancel = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(send(&mut app, cancel.clone()), Ok(cancel));
        Ok(())
    }

    #[tokio::test]
    async fn an_open_question_gets_no_key_meant_for_the_pane() -> TestResult {
        let (mut app, mut driver) = connected().await?;
        app.approval.pending_approval_dialog = Some(approval());
        for event in [
            key(KeyCode::Char('y'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Char('q'), KeyModifiers::CONTROL),
            TuiEvent::Paste("pasted".to_owned()),
        ] {
            assert_eq!(send(&mut app, event), Err(true));
        }
        assert!(app.approval.pending_approval_dialog.is_some());
        assert!(app.assistant.is_open());
        assert!(matches!(driver.0.try_recv(), Err(TryRecvError::Empty)));
        let text = screen(&app, 140, 40)?;
        assert!(text.contains("Session chat needs an answer"), "{text}");
        assert!(!text.contains("pasted"), "{text}");
        // Only the switch back works; from there the pane stays closed off.
        assert_eq!(toggle(&mut app), Err(true));
        assert!(!app.assistant.is_focused());
        let answer = key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(send(&mut app, answer.clone()), Ok(answer));
        assert_eq!(toggle(&mut app), Err(false));
        assert!(!app.assistant.is_focused());
        Ok(())
    }

    #[tokio::test]
    async fn a_question_without_room_for_the_pane_says_how_to_answer() -> TestResult {
        let (mut app, _driver) = connected().await?;
        app.approval.pending_approval_dialog = Some(approval());
        let hint = format!("Session chat needs an answer · {}", toggle_label(&app));
        // In the low terminal the question leaves the chat a single row.
        for (width, height) in [(80, 24), (80, 8)] {
            let text = screen(&app, width, height)?;
            assert!(text.contains(&hint), "{width}x{height}: {text}");
            assert!(!text.contains("Private-Row"), "{width}x{height}: {text}");
        }
        // A wide but low terminal has no rows for the pane either.
        let text = screen(&app, 140, 8)?;
        assert!(text.contains(&hint), "{text}");
        // A maximized window leaves no chat row, but the hint stays.
        app.monitoring.panels.maximized = true;
        app.monitoring.panels.focus = crate::panes::PaneFocus::Agents;
        let text = screen(&app, 80, 24)?;
        assert!(text.contains(&hint), "{text}");
        // Once the question has the keys, the hint would be wrong.
        assert_eq!(toggle(&mut app), Err(true));
        let text = screen(&app, 80, 24)?;
        assert!(!text.contains(&hint), "{text}");
        assert!(app.approval.pending_approval_dialog.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn closing_ends_the_driver_and_forgets_the_view() -> TestResult {
        let (mut app, driver) = connected().await?;
        assert_eq!(
            send(&mut app, key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Err(true)
        );
        assert!(!app.assistant.is_open() && !app.assistant.is_focused());
        settle().await;
        assert!(driver.0.is_closed());
        assert!(driver.1.is_closed());
        let text = screen(&app, 140, 40)?;
        for private in ["Marker-Name", "Private-Row", "Private-Title"] {
            assert!(!text.contains(private), "{private}: {text}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_driver_leaves_a_notice_and_reopens_on_request() -> TestResult {
        let (mut app, driver) = connected().await?;
        drop(driver);
        settle().await;
        assert_eq!(send(&mut app, TuiEvent::Draw), Ok(TuiEvent::Draw));
        let text = screen(&app, 140, 40)?;
        assert!(text.contains("Assistant · Not connected"), "{text}");
        assert!(!text.contains("Private-Row"), "{text}");
        assert!(
            app.assistant.is_focused(),
            "the focus never moves on its own"
        );
        assert_eq!(
            send(&mut app, key(KeyCode::F(5), KeyModifiers::NONE)),
            Err(true)
        );
        assert!(screen(&app, 140, 40)?.contains("Assistant · Waiting"));
        Ok(())
    }

    #[tokio::test]
    async fn private_text_stays_out_of_the_session() -> TestResult {
        let (mut app, _driver) = connected().await?;
        type_text(&mut app, "Private-Draft");
        let debug = format!("{app:?}");
        let export = format!("{:?}", app.session_ui.export_entries);
        for private in [
            "Marker-Name",
            "Private-Row",
            "Private-Title",
            "Private-Draft",
        ] {
            assert!(!debug.contains(private), "{private}");
            assert!(!export.contains(private), "{private}");
            assert!(
                !app.interaction
                    .input
                    .history()
                    .iter()
                    .any(|entry| entry.contains(private)),
                "{private}"
            );
        }
        assert_eq!(app.cells_len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn wide_and_narrow_terminals_show_header_and_status() -> TestResult {
        let (mut app, _driver) = connected().await?;
        for (width, height) in [(140, 40), (80, 24)] {
            let text = screen(&app, width, height)?;
            assert!(
                text.contains("Assistant: Marker-Name · Conversation"),
                "{width}: {text}"
            );
            assert!(text.contains("Private-Row"), "{width}: {text}");
            assert!(text.contains(" harw "), "composer at {width}: {text}");
        }
        // Without room beside the chat the unfocused pane gives way.
        assert_eq!(toggle(&mut app), Err(true));
        let chat = screen(&app, 80, 24)?;
        assert!(!chat.contains("Private-Row"), "{chat}");
        assert!(!app.assistant.contains(40, 5));
        assert!(screen(&app, 140, 40)?.contains("Private-Row"));
        assert!(app.assistant.contains(139, 1));
        Ok(())
    }

    #[tokio::test]
    async fn mouse_changes_the_focus_only_by_a_click() -> TestResult {
        let (mut app, _driver) = connected().await?;
        let mouse = |kind, column| {
            TuiEvent::Mouse(MouseEvent {
                kind,
                column,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })
        };
        let outside = mouse(MouseEventKind::Down(MouseButton::Left), 2);
        assert_eq!(send(&mut app, outside.clone()), Ok(outside));
        assert!(!app.assistant.is_focused());
        assert_eq!(
            send(&mut app, mouse(MouseEventKind::ScrollDown, 130)),
            Err(true)
        );
        assert!(!app.assistant.is_focused());
        assert_eq!(
            send(
                &mut app,
                mouse(MouseEventKind::Down(MouseButton::Left), 130)
            ),
            Err(true)
        );
        assert!(app.assistant.is_focused());
        Ok(())
    }

    #[tokio::test]
    async fn the_command_opens_closes_and_explains_itself() -> TestResult {
        let mut app = test_chat_app()?;
        for other in ["/assistants", "assistant", "/assistant\nand more"] {
            assert!(!route_assistant_command(&mut app, other), "{other}");
        }
        assert!(route_assistant_command(&mut app, " /assistant "));
        assert!(app.assistant.is_open() && app.assistant.is_focused());
        assert!(route_assistant_command(&mut app, "/assistant close"));
        assert!(!app.assistant.is_open());
        assert_eq!(app.cells_len(), 0);
        assert!(route_assistant_command(&mut app, "/assistant now"));
        assert!(!app.assistant.is_open());
        assert_eq!(app.cells_len(), 1, "only the usage is printed");
        app.interaction.hidden_commands = vec!["assistant".to_owned()];
        assert!(!route_assistant_command(&mut app, "/assistant"));
        let hidden = key(KeyCode::Char('a'), KeyModifiers::ALT);
        assert_eq!(send(&mut app, hidden.clone()), Ok(hidden));
        Ok(())
    }

    #[tokio::test]
    async fn a_closed_pane_leaves_the_layout_unchanged() -> TestResult {
        for (width, height) in [(80, 24), (100, 30), (160, 40)] {
            let mut app = test_chat_app()?;
            let before = screen(&app, width, height)?;
            let regions = app.viewport.last_regions.get();
            assert_eq!(toggle(&mut app), Err(true));
            screen(&app, width, height)?;
            assert!(route_assistant_command(&mut app, "/assistant close"));
            assert_eq!(screen(&app, width, height)?, before, "{width}x{height}");
            assert_eq!(app.viewport.last_regions.get(), regions);
        }
        Ok(())
    }
}
