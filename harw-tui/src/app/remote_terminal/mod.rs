//! A dedicated Ratatui surface for one authenticated remote PTY.
//!
//! The screen, input queue and attachment share one owner. This loop is
//! independent of chat, chat keybindings, and model context.

use std::collections::VecDeque;
use std::io::{self, IsTerminal};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt as _;
use harw_protocol::terminal::MAX_TERMINAL_DIMENSION;
use harw_session_remote::terminal::{
    Disconnect, Refusal, TerminalConnection, TerminalError, TerminalEvent, TerminalRenewal,
    TerminalSize, TerminalSnapshot,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Paragraph;
use rustix::termios::{QueueSelector, tcflush};
use tokio::signal::unix::{SignalKind, signal};

use super::terminal::TerminalGuard;

mod keyboard;
mod screen;
mod workspace;

pub(crate) use workspace::{Capture, ChatInputGeneration, Workspace, toggle_key};
pub use workspace::{
    SavedTerminalOpen, TerminalConnectionFactory, TerminalOpenLookup, TerminalOpenRequest,
    TerminalSource,
};

/// What an unfinished renewal means for the terminal itself.
const STILL_OPEN: &str = "The terminal normally stays open on its host for a limited time and can be attached again. Its generation may have changed, so read it with the terminal status command first";

/// Explains a connection that ended at its planned limit.
fn describe(error: TerminalError) -> String {
    match error {
        TerminalError::Disconnected(Disconnect::Renewal)
        | TerminalError::OutcomeUnknown(Disconnect::Renewal) => format!("{error}. {STILL_OPEN}"),
        _ => error.to_string(),
    }
}

/// The session status and local input certainty when the surface closes normally.
pub struct TerminalViewOutcome {
    pub snapshot: TerminalSnapshot,
    pub unconfirmed_input: bool,
}

/// The dimensions of the remote PTY area, reserving room for local identity and status.
pub fn local_size() -> io::Result<TerminalSize> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "interactive terminal requires a local TTY",
        ));
    }
    let (cols, rows) = crossterm::terminal::size()?;
    Ok(content_size(cols, rows))
}

pub(crate) fn content_size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize {
        rows: rows.saturating_sub(2).clamp(1, MAX_TERMINAL_DIMENSION),
        cols: cols.clamp(1, MAX_TERMINAL_DIMENSION),
    }
}

/// Acquires exclusive raw terminal ownership until detach, exit, or I/O error.
/// A nonzero offset resumes bytes into a fresh VT screen. `output_offset`
/// advances after a frame applies the bytes, including while viewing scrollback.
///
/// `dial` opens a fresh connection to the same host with all identity, route
/// and grant checks. The attachment moves to it before the connection reaches
/// its planned limit. `attached` then holds the new attachment generation.
pub async fn run<F, Fut>(
    connection: &mut TerminalConnection,
    attached: &mut TerminalSnapshot,
    caption: &str,
    output_offset: &mut u64,
    dial: F,
) -> Result<TerminalViewOutcome, String>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<TerminalConnection, String>> + Send + 'static,
{
    let size = local_size().map_err(|error| error.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let mut hangup = signal(SignalKind::hangup()).map_err(|error| error.to_string())?;
    let mut renewal = connection.renew_with(dial).map_err(describe)?;
    let mut guard = TerminalGuard::enter().map_err(|error| error.to_string())?;
    let _flush = FlushInput;
    let mut surface = Surface::new(
        attached,
        size,
        caption,
        connection.limits().max_block_bytes as usize,
        *output_offset,
    );
    let outcome = tokio::select! {
        result = surface.drive(&mut guard, connection, &mut renewal, attached, output_offset) => result,
        _ = interrupt.recv() => Err("local interrupt ended the attachment".into()),
        _ = terminate.recv() => Err("local termination ended the attachment".into()),
        _ = hangup.recv() => Err("local TTY hangup ended the attachment".into()),
    };
    outcome.map_err(|error| {
        // The handover failed, or a local signal cancelled it midway.
        let error = if surface.handing_over {
            format!("{error}. {STILL_OPEN}")
        } else {
            error
        };
        if connection.has_pending() {
            format!("{error}. The pending terminal operation remains unconfirmed")
        } else {
            error
        }
    })
}

fn initial_notice(offset: u64) -> String {
    if offset == 0 {
        "F12 Detach · Shift+PgUp/PgDn scroll".into()
    } else {
        format!("Byte continuation at {offset} · Fresh screen · F12 Detach")
    }
}

struct FlushInput;

impl Drop for FlushInput {
    fn drop(&mut self) {
        // Clear keystrokes or paste queued during teardown before restoring
        // the local tty, where a different program may immediately read stdin.
        flush_local_input();
    }
}

pub(crate) fn flush_local_input() {
    let _ = tcflush(io::stdin(), QueueSelector::IFlush);
}

enum Pending {
    Input { sent: usize, retained: bool },
    Resize,
    Detach,
}

enum Action {
    Input(Vec<u8>),
    Resize(TerminalSize),
    Detach,
}

impl Action {
    async fn send(self, connection: &mut TerminalConnection) -> Result<(), String> {
        match self {
            Self::Input(bytes) => connection.send_input(&bytes).await,
            Self::Resize(size) => connection.begin_resize(size).await,
            Self::Detach => connection.begin_detach().await,
        }
        .map_err(describe)
    }
}

struct Surface {
    parser: vt100::Parser,
    caption: String,
    desired_size: TerminalSize,
    attempted_size: TerminalSize,
    input: Vec<u8>,
    max_input: usize,
    notice: String,
    detach: bool,
    handing_over: bool,
    parsed_offset: u64,
}

impl Surface {
    fn new(
        snapshot: &TerminalSnapshot,
        desired_size: TerminalSize,
        caption: &str,
        max_input: usize,
        output_offset: u64,
    ) -> Self {
        Self {
            parser: screen::parser(snapshot.size),
            caption: crate::sanitize::sanitize_inline(caption),
            desired_size,
            attempted_size: snapshot.size,
            input: Vec::new(),
            max_input,
            notice: initial_notice(output_offset),
            detach: false,
            handing_over: false,
            parsed_offset: output_offset,
        }
    }

    async fn drive(
        &mut self,
        guard: &mut TerminalGuard,
        connection: &mut TerminalConnection,
        renewal: &mut TerminalRenewal,
        attached: &mut TerminalSnapshot,
        output_offset: &mut u64,
    ) -> Result<TerminalViewOutcome, String> {
        let mut events = EventStream::new();
        let mut in_flight = VecDeque::new();
        let mut paste_queued = false;
        loop {
            // New input waits in the local queue until the handover is over. A
            // requested detach needs no successor.
            if renewal.is_prepared() && !self.detach && in_flight.is_empty() {
                self.handing_over = true;
                if let Some(snapshot) = connection
                    .hand_over(renewal)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    *attached = snapshot;
                }
                self.handing_over = false;
            }
            // Without an attachment only the final events are left to read.
            if connection.output_offset().is_some() && (self.detach || !renewal.is_prepared()) {
                self.send_standalone(connection, &mut in_flight, &mut paste_queued)
                    .await?;
            }
            guard
                .terminal()
                .draw(|frame| self.draw(frame))
                .map_err(|error| error.to_string())?;
            *output_offset = self.parsed_offset;
            tokio::select! {
                event = events.next() => {
                    let event = event.ok_or("local terminal input ended")?.map_err(|error| error.to_string())?;
                    let is_paste = matches!(&event, Event::Paste(_));
                    let queued = self.input.len();
                    self.on_local(event);
                    paste_queued |= is_paste && self.input.len() > queued;
                }
                () = renewal.prepare() => {}
                event = connection.next_event() => {
                    let event = event.map_err(|error| match connection.partial_input_receipt() {
                        Some(receipt) => format!(
                            "PTY confirmed {} of {} bytes through offset {}. Subsequent input is unconfirmed: {}",
                            receipt.consumed_bytes, receipt.requested_bytes, receipt.offset, describe(error),
                        ),
                        None => describe(error),
                    })?;
                    let mut receipt = match &event {
                        TerminalEvent::InputConsumed { .. }
                        | TerminalEvent::Resized(_)
                        | TerminalEvent::ResizeRefused(_)
                        | TerminalEvent::Refused(_) => in_flight.pop_front().map(|(pending, _)| pending),
                        _ => None,
                    };
                    if let (TerminalEvent::InputConsumed { bytes, .. }, Some(Pending::Input { sent, .. })) =
                        (&event, &receipt)
                        && bytes < sent
                    {
                        self.notice = format!("PTY accepted {bytes} of {sent} bytes · Remaining input discarded · F12 Detach");
                    }
                    if let Some(mut outcome) = self.on_remote(event, &mut receipt)? {
                        outcome.unconfirmed_input = in_flight.iter().any(|(pending, _)| matches!(pending, Pending::Input { .. }));
                        return Ok(outcome);
                    }
                }
            }
        }
    }

    async fn send_standalone(
        &mut self,
        connection: &mut TerminalConnection,
        in_flight: &mut VecDeque<(Pending, bool)>,
        paste_queued: &mut bool,
    ) -> Result<(), String> {
        if self.detach {
            self.input.clear();
            *paste_queued = false;
            if in_flight.is_empty() {
                Action::Detach.send(connection).await?;
                in_flight.push_back((Pending::Detach, true));
            }
            return Ok(());
        }
        // A paste or legacy input frame waits for its receipt. Short input
        // and resize may spend only credit explicitly offered by the SDK.
        if in_flight.iter().any(|(_, blocking)| *blocking) {
            return Ok(());
        }
        if self.desired_size != self.attempted_size
            && !in_flight
                .iter()
                .any(|(pending, _)| matches!(pending, Pending::Resize))
        {
            if in_flight.is_empty() {
                Action::Resize(self.desired_size).send(connection).await?;
            } else if connection.can_send_immediate_resize() {
                connection
                    .send_immediate_resize(self.desired_size)
                    .await
                    .map_err(describe)?;
            } else {
                return Ok(());
            }
            self.attempted_size = self.desired_size;
            in_flight.push_back((Pending::Resize, false));
            return Ok(());
        }

        let sent = self.input.len();
        if sent == 0 {
            return Ok(());
        }
        let immediate = !*paste_queued && connection.can_send_immediate_input(sent);
        if immediate {
            connection
                .send_immediate_input(&self.input)
                .await
                .map_err(describe)?;
        } else if in_flight.is_empty() {
            connection.send_input(&self.input).await.map_err(describe)?;
        } else {
            return Ok(());
        }
        self.input.clear();
        *paste_queued = false;
        in_flight.push_back((
            Pending::Input {
                sent,
                retained: false,
            },
            !immediate,
        ));
        Ok(())
    }

    fn next_action(&mut self) -> Option<(Pending, Action)> {
        if self.detach {
            self.input.clear();
            Some((Pending::Detach, Action::Detach))
        } else if self.desired_size != self.attempted_size {
            self.attempted_size = self.desired_size;
            Some((Pending::Resize, Action::Resize(self.desired_size)))
        } else if self.input.is_empty() {
            None
        } else {
            Some((
                Pending::Input {
                    sent: self.input.len(),
                    retained: true,
                },
                Action::Input(self.input.clone()),
            ))
        }
    }

    fn clear_input(&mut self, pending: &mut Option<Pending>) {
        self.input.clear();
        if let Some(Pending::Input { retained, .. }) = pending {
            *retained = false;
        }
    }

    fn on_remote(
        &mut self,
        event: TerminalEvent,
        pending: &mut Option<Pending>,
    ) -> Result<Option<TerminalViewOutcome>, String> {
        match event {
            TerminalEvent::Output(block) => {
                self.parser.process(&block.bytes);
                self.parsed_offset = block.offset.saturating_add(block.bytes.len() as u64);
            }
            TerminalEvent::OutputGap { from, to } => {
                let (rows, cols) = self.parser.screen().size();
                self.parser = screen::parser(TerminalSize { rows, cols });
                self.notice = format!("Output gap {from}…{to} · F12 Detach");
                self.parsed_offset = to;
            }
            TerminalEvent::InputConsumed { bytes, .. } => match pending.take() {
                Some(Pending::Input { sent, retained }) if bytes <= sent => {
                    if retained {
                        self.input.drain(..bytes);
                    }
                }
                _ => return Err("unexpected terminal input acknowledgment".into()),
            },
            TerminalEvent::Resized(size) => {
                self.parser.set_size(size.rows, size.cols);
                *pending = None;
            }
            TerminalEvent::ResizeRefused(_) => {
                if !matches!(pending.take(), Some(Pending::Resize)) {
                    return Err("unexpected terminal resize refusal".into());
                }
                self.notice = "Remote PTY kept its previous size · F12 Detach".into();
            }
            TerminalEvent::Detached(snapshot) | TerminalEvent::State(snapshot) => {
                return Ok(Some(TerminalViewOutcome {
                    snapshot,
                    unconfirmed_input: matches!(pending, Some(Pending::Input { .. })),
                }));
            }
            TerminalEvent::Refused(code) => match pending.take() {
                Some(Pending::Input { sent, retained }) if code == Refusal::Backpressure => {
                    if retained {
                        self.input.drain(..sent);
                    }
                    self.notice =
                        "Input discarded because the remote PTY was busy · F12 Detach".into();
                }
                Some(Pending::Resize) => {
                    self.notice = format!("Resize refused ({code}) · F12 Detach")
                }
                _ => return Err(code.to_string()),
            },
            _ => return Err("unexpected remote terminal event".into()),
        }
        Ok(None)
    }

    fn on_local(&mut self, event: Event) {
        match event {
            Event::Resize(cols, rows) => self.desired_size = content_size(cols, rows),
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Paste(paste) if !self.detach => {
                let content = paste.as_bytes();
                if self.parser.screen().bracketed_paste() {
                    let start = b"\x1b[200~";
                    let end = b"\x1b[201~";
                    if content.len() > self.max_input.saturating_sub(start.len() + end.len()) {
                        self.notice = "Paste exceeds the terminal input limit · F12 Detach".into();
                        return;
                    }
                    self.queue(&[start.as_slice(), content, end.as_slice()].concat());
                } else {
                    self.queue(content);
                }
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollUp => self.scroll(3, true),
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollDown => {
                self.scroll(3, false)
            }
            _ => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::F(12) && key.modifiers.is_empty() {
            self.detach = true;
            self.notice = "Detaching…".into();
        } else if key.modifiers == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let page = usize::from(self.parser.screen().size().0);
            self.scroll(page, key.code == KeyCode::PageUp);
        } else if !self.detach {
            self.parser.set_scrollback(0);
            let bytes = keyboard::encode(key, self.parser.screen().application_cursor());
            self.queue(&bytes);
        }
    }

    fn queue(&mut self, bytes: &[u8]) {
        if bytes.len() <= self.max_input.saturating_sub(self.input.len()) {
            self.input.extend_from_slice(bytes);
        } else {
            self.notice = "Input queue is full · F12 Detach".into();
        }
    }

    fn scroll(&mut self, rows: usize, up: bool) {
        let current = self.parser.screen().scrollback();
        self.parser.set_scrollback(if up {
            current.saturating_add(rows)
        } else {
            current.saturating_sub(rows)
        });
    }

    fn display_notice(&self) -> String {
        if self.parser.screen().scrollback() == 0 {
            self.notice.clone()
        } else {
            format!("Scrollback · Output continues applying · {}", self.notice)
        }
    }

    fn draw(&self, frame: &mut Frame<'_>) {
        self.draw_in(frame, frame.area());
    }

    fn draw_in(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.height == 0 {
            return;
        }
        frame.render_widget(
            Paragraph::new(self.caption.as_str()).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height < 2 {
            return;
        }
        let body = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(2),
        );
        let remote = self.parser.screen();
        screen::render(remote, body, frame.buffer_mut());
        if !remote.hide_cursor() && remote.scrollback() == 0 {
            let (row, col) = remote.cursor_position();
            if row < body.height && col < body.width {
                frame.set_cursor_position((body.x + col, body.y + row));
            }
        }
        frame.render_widget(
            Paragraph::new(self.display_notice()).style(Style::default().fg(Color::Cyan)),
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_session_remote::terminal::{TerminalHandle, TerminalState};

    fn attached(size: TerminalSize) -> TerminalSnapshot {
        TerminalSnapshot {
            handle: TerminalHandle {
                id: "11111111111111111111111111111111".into(),
                epoch: 1,
            },
            profile: "test".into(),
            open_request_id: "22222222222222222222222222222222".into(),
            state: TerminalState::Attached,
            size,
            input_offset: 0,
            output_start: 0,
            output_end: 0,
            exit_code: None,
            signal: None,
        }
    }

    #[test]
    fn chunked_link_text_stays_visible_until_a_gap_or_reattach() -> Result<(), String> {
        use harw_protocol::terminal::TerminalBlock;
        use ratatui::{Terminal, backend::TestBackend};

        fn output(surface: &mut Surface, bytes: &[u8]) -> Result<(), String> {
            let offset = surface.parsed_offset;
            let block = TerminalBlock {
                offset,
                bytes: bytes.to_vec(),
            };
            assert!(
                surface
                    .on_remote(TerminalEvent::Output(block), &mut None)?
                    .is_none()
            );
            assert_eq!(surface.parsed_offset, offset + bytes.len() as u64);
            Ok(())
        }

        let size = TerminalSize { rows: 2, cols: 80 };
        let mut snapshot = attached(size);
        let mut surface = Surface::new(&snapshot, size, "node", 128, 0);
        // Keep the same backend across redraws so stale cells remain observable.
        let mut terminal = Terminal::new(TestBackend::new(size.cols, size.rows + 2))
            .map_err(|error| error.to_string())?;
        let mut draw = |surface: &Surface| -> Result<[String; 4], String> {
            terminal
                .draw(|frame| surface.draw(frame))
                .map_err(|error| error.to_string())?;
            let buffer = terminal.backend().buffer();
            Ok([0_u16, 1, 2, 3].map(|row| {
                let text: String = (0..size.cols)
                    .map(|col| buffer[(col, row)].symbol())
                    .collect();
                text.trim_end().to_owned()
            }))
        };

        // Force a redraw at every split in the OSC commands and the UTF-8 label.
        output(&mut surface, b"old\r\n")?;
        let open = "\x1b]8;;https://metadata.invalid\x1b\\";
        let label = "Grüße €";
        let close = "\x1b]8;;\x1b\\\x1b]52;c;clip\x07";
        let mut visible = "";
        for (index, byte) in format!("{open}{label}{close}").bytes().enumerate() {
            output(&mut surface, &[byte])?;
            // Partial code points and trailing controls leave the last full prefix visible.
            if let Some(prefix) = label.get(..(index + 1).saturating_sub(open.len())) {
                visible = prefix;
            }
            let [_, first, second, _] = draw(&surface)?;
            assert_eq!(first, "old");
            assert_eq!(second, visible.trim_end(), "byte {index}");
        }
        output(&mut surface, b"\r\nhttps://visible.invalid")?;
        surface.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT));
        output(&mut surface, b"/new")?;
        let [_, first, second, notice] = draw(&surface)?;
        assert_eq!(first, "old");
        assert_eq!(second, label);
        assert!(notice.starts_with("Scrollback"));
        surface.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::SHIFT));
        let [_, first, second, _] = draw(&surface)?;
        assert_eq!(first, label);
        assert_eq!(second, "https://visible.invalid/new");

        // A gap while scrolled discards history and an incomplete UTF-8 sequence.
        surface.scroll(1, true);
        output(&mut surface, b"\xe2\x82")?;
        let from = surface.parsed_offset;
        let to = from + 10;
        let gap = TerminalEvent::OutputGap { from, to };
        assert!(surface.on_remote(gap, &mut None)?.is_none());
        assert_eq!(surface.parsed_offset, to);
        surface.scroll(1, true);
        let [_, first, second, notice] = draw(&surface)?;
        assert!(first.is_empty() && second.is_empty());
        assert!(notice.starts_with(&format!("Output gap {from}…{to}")));
        output(
            &mut surface,
            b"after gap\r\nnext\r\nprompt\x1b]8;;https://unfinished.invalid",
        )?;
        surface.scroll(1, true);
        let [_, first, second, _] = draw(&surface)?;
        assert_eq!(first, "after gap");
        assert_eq!(second, "next");

        // Reattach at the drawn byte offset while the previous OSC is still open.
        snapshot.output_start = to;
        snapshot.output_end = surface.parsed_offset;
        surface.queue(b"queued");
        drop(surface);
        let mut resumed = Surface::new(&snapshot, size, "node", 128, snapshot.output_end);
        assert_eq!(resumed.parsed_offset, snapshot.output_end);
        assert!(resumed.next_action().is_none());
        let [_, first, second, notice] = draw(&resumed)?;
        assert!(first.is_empty() && second.is_empty());
        assert_eq!(notice, initial_notice(snapshot.output_end));
        assert!(notice.contains("Fresh screen"));
        output(&mut resumed, b"new")?;
        resumed.scroll(1, true);
        let [_, first, second, _] = draw(&resumed)?;
        assert_eq!(first, "new");
        assert!(second.is_empty());
        Ok(())
    }

    #[test]
    fn only_a_planned_limit_points_to_the_terminal_that_stays_open() {
        for error in [
            TerminalError::Disconnected(Disconnect::Renewal),
            TerminalError::OutcomeUnknown(Disconnect::Renewal),
        ] {
            assert_eq!(describe(error), format!("{error}. {STILL_OPEN}"));
        }
        for error in [
            TerminalError::Disconnected(Disconnect::Transport),
            TerminalError::OutcomeUnknown(Disconnect::Denied),
            TerminalError::Refused(Refusal::Stale),
        ] {
            assert_eq!(describe(error), error.to_string());
        }
    }

    #[test]
    fn switching_away_discards_the_suffix_of_an_outstanding_input_block() -> Result<(), String> {
        let size = TerminalSize { rows: 24, cols: 80 };
        let snapshot = attached(size);
        let mut screen = Surface::new(&snapshot, size, "node", 128, 0);
        screen.queue(b"before switching");
        let mut pending = screen.next_action().map(|(pending, _)| pending);
        screen.clear_input(&mut pending);
        screen.queue(b"after returning");
        assert!(
            screen
                .on_remote(
                    TerminalEvent::InputConsumed {
                        offset: 2,
                        bytes: 2
                    },
                    &mut pending
                )?
                .is_none()
        );
        let Some((Pending::Input { sent, .. }, Action::Input(bytes))) = screen.next_action() else {
            return Err("expected fresh focused input".into());
        };
        assert_eq!(sent, b"after returning".len());
        assert_eq!(bytes, b"after returning");
        Ok(())
    }
}
