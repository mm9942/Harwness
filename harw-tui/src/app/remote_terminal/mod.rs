//! A dedicated Ratatui surface for one authenticated remote PTY.
//!
//! The screen, input queue and attachment share one owner. This loop is
//! independent of chat, chat keybindings, and model context.

use std::io::{self, IsTerminal};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt as _;
use harw_protocol::terminal::MAX_TERMINAL_DIMENSION;
use harw_session_remote::terminal::{
    Refusal, TerminalConnection, TerminalEvent, TerminalSize, TerminalSnapshot,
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

fn content_size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize {
        rows: rows.saturating_sub(2).clamp(1, MAX_TERMINAL_DIMENSION),
        cols: cols.clamp(1, MAX_TERMINAL_DIMENSION),
    }
}

/// Acquires exclusive raw terminal ownership until detach, exit, or I/O error.
/// A nonzero offset resumes bytes into a fresh VT screen. `output_offset`
/// advances after a frame applies the bytes, including while viewing scrollback.
pub async fn run(
    connection: &mut TerminalConnection,
    attached: &TerminalSnapshot,
    caption: &str,
    output_offset: &mut u64,
) -> Result<TerminalViewOutcome, String> {
    let size = local_size().map_err(|error| error.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let mut hangup = signal(SignalKind::hangup()).map_err(|error| error.to_string())?;
    let mut guard = TerminalGuard::enter().map_err(|error| error.to_string())?;
    let _flush = FlushInput;
    let mut surface = Surface {
        parser: screen::parser(attached.size),
        caption: crate::sanitize::sanitize_inline(caption),
        desired_size: size,
        attempted_size: attached.size,
        input: Vec::new(),
        max_input: connection.limits().max_block_bytes as usize,
        notice: initial_notice(*output_offset),
        detach: false,
    };
    let outcome = tokio::select! {
        result = surface.drive(&mut guard, connection, output_offset) => result,
        _ = interrupt.recv() => Err("local interrupt ended the attachment".into()),
        _ = terminate.recv() => Err("local termination ended the attachment".into()),
        _ = hangup.recv() => Err("local TTY hangup ended the attachment".into()),
    };
    outcome.map_err(|error| {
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
        let _ = tcflush(io::stdin(), QueueSelector::IFlush);
    }
}

enum Pending {
    Input(usize),
    Resize,
    Detach,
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
}

impl Surface {
    async fn drive(
        &mut self,
        guard: &mut TerminalGuard,
        connection: &mut TerminalConnection,
        output_offset: &mut u64,
    ) -> Result<TerminalViewOutcome, String> {
        let mut events = EventStream::new();
        let mut pending = None;
        let mut rendered_offset = *output_offset;
        loop {
            guard
                .terminal()
                .draw(|frame| self.draw(frame))
                .map_err(|err| err.to_string())?;
            *output_offset = rendered_offset;
            if pending.is_none() {
                pending = self.submit(connection).await?;
            }
            tokio::select! {
                event = events.next() => {
                    let event = event.ok_or("local terminal input ended")?.map_err(|err| err.to_string())?;
                    self.on_local(event);
                }
                event = connection.next_event() => match event.map_err(|error| error.to_string())? {
                    TerminalEvent::Output(block) => {
                        self.parser.process(&block.bytes);
                        rendered_offset = block.offset.saturating_add(block.bytes.len() as u64);
                    }
                    TerminalEvent::OutputGap { from, to } => {
                        let (rows, cols) = self.parser.screen().size();
                        self.parser = screen::parser(TerminalSize { rows, cols });
                        self.notice = format!("Output gap {from}…{to} · F12 Detach");
                        rendered_offset = to;
                    }
                    TerminalEvent::InputConsumed { bytes, .. } => {
                        if !matches!(pending.take(), Some(Pending::Input(sent)) if bytes <= sent) {
                            return Err("unexpected terminal input acknowledgment".into());
                        }
                        self.input.drain(..bytes);
                    }
                    TerminalEvent::Resized(size) => {
                        self.parser.set_size(size.rows, size.cols);
                        pending = None;
                    }
                    TerminalEvent::Detached(snapshot) | TerminalEvent::State(snapshot) => {
                        return Ok(TerminalViewOutcome {
                            snapshot,
                            unconfirmed_input: matches!(pending, Some(Pending::Input(_))),
                        });
                    }
                    TerminalEvent::Refused(code) => match pending.take() {
                        Some(Pending::Input(sent)) => {
                            self.input.drain(..sent);
                            self.notice = if code == Refusal::Backpressure {
                                "Input discarded because the remote PTY was busy · F12 Detach".into()
                            } else {
                                format!("Input refused ({code}) · F12 Detach")
                            };
                        }
                        Some(Pending::Resize) => self.notice = format!("Resize refused ({code}) · F12 Detach"),
                        _ => return Err(code.to_string()),
                    },
                    _ => return Err("unexpected remote terminal event".into()),
                }
            }
        }
    }

    async fn submit(
        &mut self,
        connection: &mut TerminalConnection,
    ) -> Result<Option<Pending>, String> {
        let pending = if self.detach {
            self.input.clear();
            connection
                .begin_detach()
                .await
                .map_err(|error| error.to_string())?;
            Some(Pending::Detach)
        } else if self.desired_size != self.attempted_size {
            self.attempted_size = self.desired_size;
            connection
                .begin_resize(self.desired_size)
                .await
                .map_err(|error| error.to_string())?;
            Some(Pending::Resize)
        } else if self.input.is_empty() {
            None
        } else {
            connection
                .send_input(&self.input)
                .await
                .map_err(|error| error.to_string())?;
            Some(Pending::Input(self.input.len()))
        };
        Ok(pending)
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
        let area = frame.area();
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
