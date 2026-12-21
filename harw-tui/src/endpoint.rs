//! Independent, ephemeral diagnostic view. Only closed protocol stages and
//! sanitized identifiers reach the terminal. No session text or shell input.

use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Stdout},
    time::Duration,
};

use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use harw_protocol::endpoint::{DiagnosticEvent, EndpointDescriptor};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph},
};

use crate::sanitize::sanitize_inline;

/// Local input only. Capture and subscription are managed independently.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    /// Close this visit.
    Quit,
    /// Read the next page.
    Read,
    /// Start or end this visit's subscription.
    Follow,
    /// Inspect duration and scope before confirmation.
    Review,
    /// Accept the rendered capture review.
    Confirm,
    /// Decline a pending review.
    Cancel,
    /// Stop the capture on this visit.
    Stop,
}

/// Display-only projection, bounded by the calling controller.
pub struct Frame<'a> {
    pub key: &'a str,
    pub endpoint: &'a EndpointDescriptor,
    pub events: &'a VecDeque<DiagnosticEvent>,
    pub cursor: u64,
    pub dropped: u64,
    pub gap: bool,
    pub remaining: u16,
    pub subscribed: bool,
    pub capture: Option<u64>,
    pub review: Option<u16>,
    pub notice: &'a str,
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}

/// Restores the terminal on return, errors and unwinding.
pub struct Console {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    _restore: Restore,
    reviewing: bool,
    visible: bool,
}

impl Console {
    /// Open on a real terminal and disable interpretation of pasted keys.
    ///
    /// # Errors
    /// Returns an error when this terminal cannot display a full-screen view.
    pub fn open() -> io::Result<Self> {
        if !io::stdin().is_terminal()
            || !io::stdout().is_terminal()
            || terminal::is_raw_mode_enabled()?
        {
            return Err(io::Error::other("Keine freie interaktive Konsole."));
        }
        terminal::enable_raw_mode()?;
        let restore = Restore;
        execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self {
            terminal,
            _restore: restore,
            reviewing: false,
            visible: false,
        })
    }

    /// Render a projection and allow confirmation only if the key and scope fit.
    ///
    /// # Errors
    /// Propagates terminal errors.
    pub fn draw(&mut self, data: &Frame<'_>) -> io::Result<()> {
        self.reviewing = data.review.is_some();
        let mut visible = false;
        self.terminal.draw(|frame| {
            let area = frame.area();
            if area.width < 64 || area.height < 14 {
                frame.render_widget(
                    Paragraph::new("Fenster auf mindestens 64 × 14 vergrößern. Q beendet."),
                    area,
                );
                return;
            }
            visible = true;
            let [header, list, footer] = Layout::vertical([
                Constraint::Length(4),
                Constraint::Min(4),
                Constraint::Length(5),
            ])
            .areas(area);
            let accent = Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD);
            let limited = Style::default().fg(Color::Yellow);
            let key = sanitize_inline(data.key);
            let node = sanitize_inline(data.endpoint.target.node.as_str());
            let header_lines = vec![
                Line::styled(format!(" {key}  ·  noch {} s", data.remaining), accent),
                Line::from(format!(
                    " {:?} / {:?}  ·  {node}",
                    data.endpoint.kind, data.endpoint.domain
                )),
            ];
            frame.render_widget(
                Paragraph::new(header_lines).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" Harw · Diagnose "),
                ),
                header,
            );
            let mut rows = vec![Line::styled(
                format!(
                    " Cursor {}  ·  {} verworfen{}",
                    data.cursor,
                    data.dropped,
                    if data.gap { "  ·  Lücke" } else { "" },
                ),
                if data.gap { limited } else { Style::default() },
            )];
            if data.events.is_empty() {
                rows.push(Line::from(" Noch keine Ereignisse."));
            }
            let n = usize::from(list.height.saturating_sub(3));
            rows.extend(
                data.events
                    .iter()
                    .skip(data.events.len().saturating_sub(n))
                    .map(|event| {
                        Line::from(format!(
                            " {:>6}     +{:>7} ms     {:?}",
                            event.sequence, event.elapsed_ms, event.stage
                        ))
                    }),
            );
            frame.render_widget(
                Paragraph::new(rows)
                    .block(Block::default().borders(Borders::ALL).title(" Ereignisse ")),
                list,
            );
            let sub = if data.subscribed {
                "Abo aktiv"
            } else {
                "Abo aus"
            };
            let capture = data.capture.map_or_else(
                || {
                    if data.endpoint.allow_capture {
                        "Erfassung aus".into()
                    } else {
                        "Erfassung gesperrt".into()
                    }
                },
                |id| format!("Erfassung {id}"),
            );
            let controls = if let Some(seconds) = data.review {
                vec![
                    Line::styled(format!(" {key} · {:?}", data.endpoint.domain), limited),
                    Line::from(format!(" Fortschritt für höchstens {seconds} s erfassen?")),
                    Line::styled(" J bestätigen    Esc abbrechen", accent),
                ]
            } else {
                vec![
                    Line::styled(format!(" {sub}  ·  {capture}"), accent),
                    Line::from(format!(" {}", sanitize_inline(data.notice))),
                    Line::from(" R lesen   F Abo   C erfassen   X stoppen   Q schließen"),
                ]
            };
            frame.render_widget(
                Paragraph::new(controls).block(Block::default().borders(Borders::ALL)),
                footer,
            );
        })?;
        self.visible = visible;
        Ok(())
    }

    /// Nonblocking input, ignoring paste, key repeat and release events.
    ///
    /// # Errors
    /// Propagates input errors.
    pub fn input(&self) -> io::Result<Option<Command>> {
        if !event::poll(Duration::ZERO)? {
            return Ok(None);
        }
        Ok(command(event::read()?, self.reviewing, self.visible))
    }
}

fn command(event: Event, reviewing: bool, visible: bool) -> Option<Command> {
    let Event::Key(key) = event else { return None };
    if key.kind != KeyEventKind::Press {
        return None;
    }
    match (key.code, key.modifiers, reviewing) {
        (KeyCode::Char('c'), KeyModifiers::CONTROL, _)
        | (KeyCode::Char('q'), KeyModifiers::NONE, _)
        | (KeyCode::Esc, KeyModifiers::NONE, false) => Some(Command::Quit),
        (KeyCode::Esc, KeyModifiers::NONE, true) => Some(Command::Cancel),
        (KeyCode::Char('j'), KeyModifiers::NONE, true) if visible => Some(Command::Confirm),
        (KeyCode::Char('r'), KeyModifiers::NONE, false) if visible => Some(Command::Read),
        (KeyCode::Char('f'), KeyModifiers::NONE, false) if visible => Some(Command::Follow),
        (KeyCode::Char('c'), KeyModifiers::NONE, false) if visible => Some(Command::Review),
        (KeyCode::Char('x'), KeyModifiers::NONE, false) if visible => Some(Command::Stop),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn paste_repeat_and_hidden_review_cannot_accept() {
        let mut key = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(command(Event::Key(key), true, true), Some(Command::Confirm));
        assert_eq!(command(Event::Key(key), false, true), None);
        assert_eq!(command(Event::Key(key), true, false), None);
        key.kind = KeyEventKind::Repeat;
        assert_eq!(command(Event::Key(key), true, true), None);
        assert_eq!(command(Event::Paste("j".into()), true, true), None);
    }
}
