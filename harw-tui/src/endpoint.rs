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
use harw_config::UiLanguage;
use harw_protocol::{
    HostedState,
    endpoint::{
        ApprovalClass, DiagnosticEvent, DiagnosticStage, EndpointDescriptor, EndpointPresence,
        Observed, ProviderClass, SessionInspect, SessionOwner, WaitReason, WorkCounts,
    },
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph},
};

use crate::{
    i18n::{tr_args_for, tr_for},
    sanitize::sanitize_inline,
};

/// Name an observed presence for any device list.
#[must_use]
pub fn presence_label(language: UiLanguage, presence: EndpointPresence) -> &'static str {
    match presence {
        EndpointPresence::Reachable => tr_for(language, "personal.presence_reachable", "Reachable"),
        EndpointPresence::Starting => tr_for(language, "personal.presence_starting", "Starting"),
        EndpointPresence::Suspended => tr_for(language, "personal.presence_suspended", "Suspended"),
        EndpointPresence::Offline => tr_for(language, "personal.presence_offline", "Offline"),
        EndpointPresence::Unknown => tr_for(language, "personal.presence_unknown", "Unknown"),
    }
}

/// The issuer's verification time in the local time zone. Its age is not
/// derived, because the two clocks may differ.
#[must_use]
pub fn observed_time(unix_ms: u64) -> String {
    i64::try_from(unix_ms)
        .ok()
        .and_then(|value| jiff::Timestamp::from_millisecond(value).ok())
        .map_or_else(
            || "—".into(),
            |time| {
                time.to_zoned(jiff::tz::TimeZone::system())
                    .strftime("%Y-%m-%d %H:%M:%S")
                    .to_string()
            },
        )
}

fn unknown(language: UiLanguage) -> &'static str {
    tr_for(language, "personal.presence_unknown", "Unknown")
}

fn age(language: UiLanguage, age_ms: u64) -> String {
    tr_args_for(
        language,
        "personal.inspect_age",
        "{seconds} s ago",
        &[("seconds", &(age_ms / 1000).to_string())],
    )
}

/// The value with its certainty and age. An unknown value is only named so.
fn observation<T>(
    language: UiLanguage,
    observed: &Observed<T>,
    text: impl FnOnce(&T) -> String,
) -> String {
    let Some(value) = observed.value() else {
        return unknown(language).into();
    };
    let mut shown = text(value);
    let limit = match observed {
        Observed::Partial { .. } => {
            Some(tr_for(language, "personal.inspect_partial", "incomplete"))
        }
        Observed::Stale { .. } => Some(tr_for(language, "personal.inspect_stale", "outdated")),
        Observed::Known { .. } | Observed::Unknown => None,
    };
    if let Some(limit) = limit {
        shown.push_str(&format!(" ({limit})"));
    }
    if let Some(age_ms) = observed.age_ms().filter(|age_ms| *age_ms > 0) {
        shown.push_str(&format!(" · {}", age(language, age_ms)));
    }
    shown
}

fn state_label(language: UiLanguage, state: &HostedState) -> &'static str {
    match state {
        HostedState::Idle => tr_for(language, "personal.inspect_state_idle", "idle"),
        HostedState::Running => tr_for(language, "personal.inspect_state_running", "running"),
        HostedState::WaitingForApproval => tr_for(
            language,
            "personal.inspect_state_waiting_approval",
            "waiting for approval",
        ),
        HostedState::WaitingForChild => tr_for(
            language,
            "personal.inspect_state_waiting_child",
            "waiting for an agent",
        ),
        HostedState::Queued { .. } => tr_for(language, "personal.inspect_state_queued", "queued"),
        HostedState::Interrupted => tr_for(
            language,
            "personal.inspect_state_interrupted",
            "interrupted",
        ),
        HostedState::Failed => tr_for(language, "personal.inspect_state_failed", "failed"),
        HostedState::Closed => tr_for(language, "personal.inspect_state_closed", "closed"),
    }
}

/// Name a closed stage for people.
#[must_use]
pub fn stage_text(language: UiLanguage, stage: DiagnosticStage) -> String {
    let state = |state: HostedState| state_label(language, &state);
    match stage {
        DiagnosticStage::Idle => state(HostedState::Idle),
        DiagnosticStage::WaitingForApproval => state(HostedState::WaitingForApproval),
        DiagnosticStage::WaitingForChild => state(HostedState::WaitingForChild),
        DiagnosticStage::Queued => state(HostedState::Queued { depth: 0 }),
        DiagnosticStage::TurnAborted => state(HostedState::Interrupted),
        DiagnosticStage::TurnFailed => state(HostedState::Failed),
        DiagnosticStage::EndOfStream => state(HostedState::Closed),
        DiagnosticStage::TurnStarted => {
            tr_for(language, "personal.inspect_stage_started", "turn started")
        }
        DiagnosticStage::AnswerProgress => {
            tr_for(language, "personal.inspect_stage_answer", "answering")
        }
        DiagnosticStage::ReasoningProgress => {
            tr_for(language, "personal.inspect_stage_reasoning", "reasoning")
        }
        DiagnosticStage::TurnCompleted => tr_for(
            language,
            "personal.inspect_stage_completed",
            "turn completed",
        ),
        DiagnosticStage::ProviderRequestStarted => {
            tr_for(language, "personal.inspect_stage_request", "request sent")
        }
        DiagnosticStage::ProviderFirstByte => tr_for(
            language,
            "personal.inspect_stage_first_output",
            "first output received",
        ),
        DiagnosticStage::ProviderStreamFinished => tr_for(
            language,
            "personal.inspect_stage_stream_finished",
            "response finished",
        ),
        DiagnosticStage::Attached => tr_for(
            language,
            "personal.inspect_stage_attached",
            "session attached",
        ),
        DiagnosticStage::Detached => tr_for(
            language,
            "personal.inspect_stage_detached",
            "session detached",
        ),
        DiagnosticStage::Reattach => tr_for(
            language,
            "personal.inspect_stage_reattach",
            "reattaching the session",
        ),
        DiagnosticStage::Refresh => {
            tr_for(language, "personal.inspect_stage_refresh", "refreshing")
        }
        DiagnosticStage::ConnectionError => tr_for(
            language,
            "personal.inspect_stage_connection_error",
            "connection error",
        ),
        DiagnosticStage::ProtocolError => tr_for(
            language,
            "personal.inspect_stage_protocol_error",
            "protocol error",
        ),
        DiagnosticStage::Revoked => tr_for(
            language,
            "personal.inspect_stage_revoked",
            "access withdrawn",
        ),
        DiagnosticStage::Connecting => {
            tr_for(language, "personal.inspect_stage_connecting", "connecting")
        }
        DiagnosticStage::Connected => {
            tr_for(language, "personal.inspect_stage_connected", "connected")
        }
        DiagnosticStage::Cancelled => {
            tr_for(language, "personal.inspect_stage_cancelled", "cancelled")
        }
        DiagnosticStage::Disconnected => tr_for(
            language,
            "personal.inspect_stage_disconnected",
            "disconnected",
        ),
        DiagnosticStage::ReducerApplied => {
            tr_for(language, "personal.inspect_stage_applied", "data applied")
        }
        DiagnosticStage::FrameRendered => tr_for(
            language,
            "personal.inspect_stage_rendered",
            "shown on the display",
        ),
        DiagnosticStage::UiStalled => tr_for(
            language,
            "personal.inspect_stage_stalled",
            "display stalled",
        ),
    }
    .into()
}

fn counts_text(language: UiLanguage, counts: &WorkCounts) -> String {
    tr_args_for(
        language,
        "personal.inspect_counts",
        "{running} running, {waiting} waiting, {done} done, {failed} failed",
        &[
            ("running", &counts.running.to_string()),
            ("waiting", &counts.waiting.to_string()),
            ("done", &counts.done.to_string()),
            ("failed", &counts.failed.to_string()),
        ],
    )
}

/// Why the session does not move. An unknown state is not "no reason".
fn reason_text(
    language: UiLanguage,
    inspect: &SessionInspect,
    last_event_age_ms: Option<u64>,
) -> &'static str {
    match inspect.wait_reason(last_event_age_ms) {
        Some(WaitReason::Approval) => tr_for(
            language,
            "personal.inspect_reason_approval",
            "an approval is open",
        ),
        Some(WaitReason::Question) => tr_for(
            language,
            "personal.inspect_reason_question",
            "a question is open",
        ),
        Some(WaitReason::Child) => tr_for(
            language,
            "personal.inspect_reason_child",
            "a helper agent is still working",
        ),
        Some(WaitReason::Queue) => tr_for(
            language,
            "personal.inspect_reason_queue",
            "waiting in the queue",
        ),
        Some(WaitReason::ModelStart) => tr_for(
            language,
            "personal.inspect_reason_model_start",
            "the model has not started to answer",
        ),
        Some(WaitReason::ModelOutput) => tr_for(
            language,
            "personal.inspect_reason_model_output",
            "the model stopped sending",
        ),
        Some(WaitReason::NoProgress) => tr_for(
            language,
            "personal.inspect_reason_no_progress",
            "no new step for some time",
        ),
        Some(WaitReason::Connection) => tr_for(
            language,
            "personal.inspect_reason_connection",
            "the connection was interrupted",
        ),
        Some(WaitReason::Interrupted) => tr_for(
            language,
            "personal.inspect_reason_interrupted",
            "the turn was interrupted",
        ),
        Some(WaitReason::Failed) => tr_for(
            language,
            "personal.inspect_reason_failed",
            "the turn failed",
        ),
        Some(WaitReason::Closed) => tr_for(
            language,
            "personal.inspect_reason_closed",
            "the chat is closed",
        ),
        None if inspect.state.value().is_none() => unknown(language),
        None => tr_for(language, "personal.inspect_reason_none", "no known reason"),
    }
}

/// Render a full inspection, one line per fact. The command line and the
/// console show the same lines.
#[must_use]
pub fn inspect_lines(
    language: UiLanguage,
    inspect: &SessionInspect,
    last_event_age_ms: Option<u64>,
) -> Vec<String> {
    let owner = match inspect.owner {
        SessionOwner::Server => tr_for(
            language,
            "personal.inspect_owner_server",
            "Runs on the server",
        ),
        SessionOwner::Device => tr_for(
            language,
            "personal.inspect_owner_device",
            "Runs on the device",
        ),
    };
    let state = observation(language, &inspect.state, |state| {
        let label = state_label(language, state);
        match state {
            HostedState::Queued { depth } => format!("{label} ({depth})"),
            _ => label.into(),
        }
    });
    let approval = observation(language, &inspect.approval, |pending| match pending {
        None => tr_for(language, "personal.inspect_none", "none").into(),
        Some(pending) => {
            let kind = match pending.kind {
                ApprovalClass::Command => {
                    tr_for(language, "personal.inspect_kind_command", "command")
                }
                ApprovalClass::Patch => {
                    tr_for(language, "personal.inspect_kind_patch", "file change")
                }
                ApprovalClass::Tool => tr_for(language, "personal.inspect_kind_tool", "tool"),
                ApprovalClass::Question => {
                    tr_for(language, "personal.inspect_kind_question", "question")
                }
            };
            format!("{kind} · {}", sanitize_inline(pending.id.as_str()))
        }
    });
    let provider = observation(language, &inspect.provider_class, |class| {
        match class {
            ProviderClass::Local => tr_for(language, "personal.inspect_class_local", "local"),
            ProviderClass::Remote => tr_for(language, "personal.inspect_class_remote", "remote"),
        }
        .into()
    });
    let attachment = observation(language, &inspect.attached, |attached| {
        if *attached {
            tr_for(
                language,
                "personal.inspect_attached",
                "a client is attached",
            )
        } else {
            tr_for(
                language,
                "personal.inspect_detached",
                "no client is attached",
            )
        }
        .into()
    });
    let facts = [
        (
            tr_for(language, "personal.inspect_reason", "Reason"),
            reason_text(language, inspect, last_event_age_ms).into(),
        ),
        (tr_for(language, "personal.inspect_state", "State"), state),
        (
            tr_for(language, "personal.inspect_stage", "Stage"),
            observation(language, &inspect.stage, |stage| {
                stage_text(language, *stage)
            }),
        ),
        (
            tr_for(language, "personal.inspect_approval", "Approval"),
            approval,
        ),
        (
            tr_for(language, "personal.inspect_request", "Model request"),
            observation(language, &inspect.provider_stage, |stage| {
                stage_text(language, *stage)
            }),
        ),
        (
            tr_for(language, "personal.inspect_provider", "Model service"),
            provider,
        ),
        (
            tr_for(language, "personal.inspect_agents", "Agents"),
            observation(language, &inspect.workers, |counts| {
                counts_text(language, counts)
            }),
        ),
        (
            tr_for(language, "personal.inspect_jobs", "Jobs"),
            observation(language, &inspect.jobs, |counts| {
                counts_text(language, counts)
            }),
        ),
        (
            tr_for(language, "personal.inspect_attachment", "Connection"),
            attachment,
        ),
        (
            tr_for(language, "personal.inspect_read_at", "Read at"),
            format!(
                "{} · {}: {}",
                observed_time(inspect.observed_at),
                tr_for(language, "personal.inspect_last_event", "Last event"),
                last_event_age_ms
                    .map_or_else(|| unknown(language).into(), |age_ms| age(language, age_ms))
            ),
        ),
    ];
    std::iter::once(format!(
        "{owner} · {}",
        sanitize_inline(inspect.session.as_str())
    ))
    .chain(
        facts
            .into_iter()
            .map(|(label, value)| format!("{label}: {value}")),
    )
    .collect()
}

/// The lines which fit. A last "…" states that some are missing.
fn fitting(lines: &[String], rows: usize) -> Vec<Line<'static>> {
    if lines.len() <= rows {
        return lines
            .iter()
            .map(|line| Line::from(format!(" {line}")))
            .collect();
    }
    lines
        .iter()
        .take(rows.saturating_sub(1))
        .map(|line| Line::from(format!(" {line}")))
        .chain(std::iter::once(Line::from(" …")))
        .collect()
}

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
    /// Show or hide the state of the selected session.
    Inspect,
}

/// Display-only projection, bounded by the calling controller.
pub struct Frame<'a> {
    pub language: UiLanguage,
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
    /// A session was selected for this visit.
    pub inspectable: bool,
    /// Its state from [`inspect_lines`], shown instead of the events.
    pub inspection: Option<&'a [String]>,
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
            let inspect_key = tr_for(data.language, "personal.inspect_key", "I session");
            let (title, rows) = if let Some(lines) = data.inspection {
                let n = usize::from(list.height.saturating_sub(2));
                (format!(" {inspect_key} "), fitting(lines, n))
            } else {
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
                (" Ereignisse ".to_owned(), rows)
            };
            frame.render_widget(
                Paragraph::new(rows).block(Block::default().borders(Borders::ALL).title(title)),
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
                let hint = if data.inspectable {
                    format!("  ·  {inspect_key}")
                } else {
                    String::new()
                };
                vec![
                    Line::styled(format!(" {sub}  ·  {capture}{hint}"), accent),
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
        (KeyCode::Char('i'), KeyModifiers::NONE, false) if visible => Some(Command::Inspect),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use harw_protocol::endpoint::PendingApproval;
    use harw_types::{ApprovalId, SessionId};

    fn inspection() -> SessionInspect {
        SessionInspect {
            session: SessionId::from_str("session"),
            owner: SessionOwner::Server,
            observed_at: 1_700_000_000_000,
            attached: Observed::Unknown,
            state: Observed::Unknown,
            stage: Observed::Unknown,
            approval: Observed::Unknown,
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        }
    }

    #[test]
    fn an_unknown_fact_is_named_and_never_shown_as_zero_or_none() {
        let lines = inspect_lines(UiLanguage::English, &inspection(), None);
        assert_eq!(lines.len(), 11);
        assert!(lines[0].ends_with("session"));
        for line in &lines[1..10] {
            assert!(line.ends_with(": Unknown"), "{line}");
        }
        assert!(lines[10].ends_with(": Unknown"));
    }

    #[test]
    fn a_pending_approval_shows_its_id_and_kind_with_certainty_and_age() {
        let mut inspect = inspection();
        inspect.approval = Observed::Known {
            value: Some(PendingApproval {
                id: ApprovalId::from_str("approval-7"),
                kind: ApprovalClass::Patch,
            }),
            age_ms: 0,
        };
        inspect.jobs = Observed::Partial {
            value: WorkCounts {
                running: 2,
                ..WorkCounts::default()
            },
            age_ms: 0,
        };
        inspect.provider_stage = Observed::Stale {
            value: DiagnosticStage::ProviderStreamFinished,
            age_ms: 4200,
        };
        let lines = inspect_lines(UiLanguage::English, &inspect, Some(3000));
        assert!(lines[4].contains("file change") && lines[4].ends_with("approval-7"));
        assert!(lines[5].ends_with("response finished (outdated) · 4 s ago"));
        assert!(lines[8].contains("2 running") && lines[8].ends_with("(incomplete)"));
        assert!(lines[10].ends_with("3 s ago"));
        inspect.approval = Observed::Known {
            value: None,
            age_ms: 0,
        };
        let lines = inspect_lines(UiLanguage::English, &inspect, None);
        assert!(lines[4].ends_with(": none"));
    }

    #[test]
    fn lines_which_do_not_fit_are_announced() {
        let lines = ["a", "b", "c"].map(str::to_owned);
        assert_eq!(fitting(&lines, 3).len(), 3);
        assert_eq!(
            fitting(&lines, 2),
            [Line::from(" a".to_owned()), Line::from(" …")]
        );
    }

    #[test]
    fn the_session_key_needs_a_visible_view_without_a_review() {
        let key = Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert_eq!(command(key.clone(), false, true), Some(Command::Inspect));
        assert_eq!(command(key.clone(), false, false), None);
        assert_eq!(command(key, true, true), None);
        let key = Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL));
        assert_eq!(command(key, false, true), None);
    }

    #[test]
    fn every_presence_has_its_own_name_and_an_invalid_time_stays_unknown() {
        let names: std::collections::BTreeSet<_> = [
            EndpointPresence::Reachable,
            EndpointPresence::Starting,
            EndpointPresence::Suspended,
            EndpointPresence::Offline,
            EndpointPresence::Unknown,
        ]
        .map(|presence| presence_label(harw_config::UiLanguage::English, presence))
        .into_iter()
        .collect();
        assert_eq!(names.len(), 5);
        assert_eq!(observed_time(u64::MAX), "—");
        assert_ne!(observed_time(1_700_000_000_000), "—");
    }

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
