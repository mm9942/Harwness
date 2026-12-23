//! Controller for the terminal projection. It retains only typed events
//! within one current observation visit.

use std::{collections::VecDeque, time::Duration};

use harw_config::UiLanguage;
use harw_protocol::endpoint::{
    CaptureState, DiagnosticEvent, DiagnosticOperation as Op, DiagnosticResult as Reply,
    EndpointDescriptor as Endpoint, EndpointDescriptorV2 as Detail,
};
use harw_tui::endpoint::{Command, Console, Frame, inspect_lines};
use harw_types::SessionId;
use tokio::time::{Instant, sleep, sleep_until};

use super::{
    client::{Client, Limits, inspect, start, text},
    random_id,
};

const FAILED: &str = "Die Diagnosekonsole ist nicht verfügbar.";

#[derive(Default)]
struct State {
    events: VecDeque<DiagnosticEvent>,
    cursor: u64,
    gap: bool,
    dropped: u64,
    subscription: Option<u64>,
    capture: Option<u64>,
    review: Option<u16>,
    /// Missing if the endpoint cannot state limits.
    limits: Option<Limits>,
    language: UiLanguage,
    /// Chosen when this view was opened, never found by it.
    session: Option<SessionId>,
    /// Shown instead of the events while it is open.
    inspection: Option<Vec<String>>,
    notice: String,
}

impl State {
    fn apply(&mut self, op: &Op, reply: Reply) {
        self.notice = match reply {
            Reply::Events {
                cursor,
                dropped,
                gap,
                events,
                remaining_secs,
            } => {
                if gap {
                    self.events.clear();
                }
                self.gap |= gap;
                self.cursor = cursor;
                self.dropped = dropped;
                self.events.extend(events);
                while self.events.len() > 80 {
                    self.events.pop_front();
                }
                if let Op::Subscribe { id, .. } = op {
                    self.subscription = Some(*id);
                }
                remaining_secs.map_or_else(
                    || "Seite aktualisiert.".into(),
                    |seconds| format!("Abo noch {seconds} s"),
                )
            }
            Reply::Unsubscribed { .. } => {
                self.subscription = None;
                "Abonnement beendet.".into()
            }
            Reply::Capture {
                id,
                remaining_secs,
                state,
            } => {
                self.capture = (state == CaptureState::Active).then_some(id);
                format!("Erfassung {state:?} · {remaining_secs} s")
            }
            Reply::InspectionV2 {
                last_event_age_ms,
                inspect,
            } => {
                self.inspection = Some(inspect_lines(self.language, &inspect, last_event_age_ms));
                String::new()
            }
            Reply::Inspection { .. } => {
                self.inspection = Some(vec![text(&reply, self.language)]);
                String::new()
            }
            Reply::Busy => "Endpunkt ausgelastet. Bitte später erneut versuchen.".into(),
            Reply::Conflict => "Kennung bereits vergeben.".into(),
            Reply::Unavailable => {
                if matches!(op, Op::Next { .. } | Op::Unsubscribe { .. }) {
                    self.subscription = None;
                }
                if matches!(op, Op::CaptureStatus { .. } | Op::StopCapture { .. }) {
                    self.capture = None;
                }
                if matches!(op, Op::Inspect { .. } | Op::InspectV2 { .. }) {
                    self.inspection = None;
                }
                "Aktion abgelaufen oder nicht mehr verfügbar.".into()
            }
            _ => "Unerwartete Antwort.".into(),
        };
    }

    fn action(
        &mut self,
        command: Command,
        detail: Option<&Detail>,
        capture_allowed: bool,
        duration_secs: u16,
    ) -> Result<Option<Op>, String> {
        let after = self.cursor;
        if matches!(command, Command::Read | Command::Follow) {
            self.inspection = None;
        }
        Ok(match command {
            Command::Quit => None,
            Command::Read => Some(Op::Snapshot { after }),
            Command::Follow => Some(match self.subscription {
                Some(id) => Op::Unsubscribe { id },
                None => Op::Subscribe {
                    id: random_id()?,
                    after,
                    duration_secs,
                },
            }),
            Command::Review => {
                if capture_allowed && self.capture.is_none() {
                    self.review = Some(duration_secs);
                } else {
                    self.notice = "Erfassung bereits aktiv oder gesperrt.".into();
                }
                None
            }
            Command::Cancel => {
                self.review = None;
                self.notice = "Erfassung abgebrochen.".into();
                None
            }
            Command::Confirm => {
                let Some(seconds) = self.review.take() else {
                    return Ok(None);
                };
                if !capture_allowed || self.capture.is_some() || duration_secs < seconds {
                    self.notice = "Restdauer zu kurz. Bitte noch einmal prüfen.".into();
                    return Ok(None);
                }
                Some(start(random_id()?, seconds, self.limits))
            }
            Command::Stop => self.capture.map(|id| Op::StopCapture { id }),
            Command::Inspect => {
                if self.inspection.take().is_some() {
                    return Ok(None);
                }
                self.session.clone().map(|session| inspect(detail, session))
            }
        })
    }

    async fn request(
        &mut self,
        client: &Client,
        endpoint: &Endpoint,
        detail: Option<&Detail>,
        op: Op,
    ) -> Result<(), String> {
        let reply = match client.ask(endpoint, detail, op.clone()).await {
            Ok(reply) => reply,
            Err(error) => {
                let (Op::StartCapture { id, .. }
                | Op::StartCaptureV2 { id, .. }
                | Op::StopCapture { id }) = op
                else {
                    return Err(error);
                };
                client
                    .query(endpoint, Op::CaptureStatus { id })
                    .await
                    .map_err(|_| format!("Erfassung {id} mit „capture-status“ prüfen. {error}"))?
            }
        };
        self.apply(&op, reply);
        Ok(())
    }
}

pub(super) async fn run(
    client: &Client,
    key: &str,
    endpoint: &Endpoint,
    detail: Option<&Detail>,
    seconds: u16,
    limits: Option<Limits>,
    session: Option<SessionId>,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(endpoint.remaining_secs));
    let mut state = State {
        limits,
        language: client.language,
        session,
        ..State::default()
    };
    state
        .request(client, endpoint, detail, Op::Snapshot { after: 0 })
        .await?;
    // The view has no field for them, so they are named before any review.
    if let Some(limits) = limits {
        state.notice = limits.text(client.language);
    }
    let mut next_fetch = Instant::now();
    let mut next_status = Instant::now();
    let mut ready = Instant::now() + Duration::from_millis(300);
    let mut screen = Console::open().map_err(|_| FAILED)?;
    while Instant::now() < deadline {
        let now = Instant::now();
        let remaining =
            u16::try_from(deadline.saturating_duration_since(now).as_secs()).unwrap_or_default();
        if remaining == 0 {
            break;
        }
        screen
            .draw(&Frame {
                language: state.language,
                key,
                endpoint,
                events: &state.events,
                cursor: state.cursor,
                gap: state.gap,
                dropped: state.dropped,
                remaining,
                subscribed: state.subscription.is_some(),
                capture: state.capture,
                review: state.review,
                inspectable: state.session.is_some(),
                inspection: state.inspection.as_deref(),
                notice: &state.notice,
            })
            .map_err(|_| FAILED)?;
        let command = screen.input().map_err(|_| FAILED)?;
        let op = if let Some(command) = command {
            if command == Command::Quit {
                break;
            }
            let duration = seconds.min(remaining.saturating_sub(1).max(1));
            state.action(command, detail, endpoint.allow_capture, duration)?
        } else if let Some(id) = state.subscription
            && now >= next_fetch
        {
            Some(Op::Next {
                id,
                after: state.cursor,
            })
        } else if let Some(id) = state.capture
            && now >= next_status
        {
            Some(Op::CaptureStatus { id })
        } else {
            None
        };
        if let Some(op) = op {
            sleep_until(ready).await;
            if Instant::now() >= deadline {
                break;
            }
            state.request(client, endpoint, detail, op.clone()).await?;
            ready = Instant::now() + Duration::from_millis(300);
            if matches!(op, Op::Next { .. } | Op::Subscribe { .. }) {
                next_fetch = Instant::now() + Duration::from_secs(1);
            } else if matches!(
                op,
                Op::StartCapture { .. } | Op::StartCaptureV2 { .. } | Op::CaptureStatus { .. }
            ) {
                next_status = Instant::now() + Duration::from_secs(2);
            }
        } else {
            sleep(Duration::from_millis(90)).await;
        }
    }
    drop(screen);
    if let Some(id) = state.capture {
        let _ = client.query(endpoint, Op::StopCapture { id }).await;
    }
    if let Some(id) = state.subscription {
        let _ = client.query(endpoint, Op::Unsubscribe { id }).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_needs_previous_exact_review_and_remaining_time() -> Result<(), String> {
        let mut state = State::default();
        assert_eq!(state.action(Command::Confirm, None, true, 20)?, None);
        state.action(Command::Review, None, false, 20)?;
        assert_eq!(state.review, None);
        state.action(Command::Review, None, true, 20)?;
        assert_eq!(state.action(Command::Confirm, None, true, 10)?, None);
        assert_eq!(state.review, None);
        state.capture = Some(42);
        state.subscription = Some(7);
        assert_eq!(
            state.action(Command::Follow, None, true, 20)?,
            Some(Op::Unsubscribe { id: 7 })
        );
        assert_eq!(
            state.action(Command::Stop, None, true, 20)?,
            Some(Op::StopCapture { id: 42 })
        );
        Ok(())
    }

    #[test]
    fn the_session_view_reads_once_and_leaves_leases_alone() -> Result<(), String> {
        let session = SessionId::try_from_str("session").map_err(|_| FAILED)?;
        let mut state = State {
            subscription: Some(7),
            capture: Some(42),
            ..State::default()
        };
        assert_eq!(state.action(Command::Inspect, None, true, 20)?, None);
        state.session = Some(session.clone());
        let operation = Op::Inspect {
            session: session.clone(),
        };
        assert_eq!(
            state.action(Command::Inspect, None, true, 20)?,
            Some(operation.clone())
        );
        let reply = Reply::Inspection {
            session,
            state: harw_protocol::HostedState::Idle,
            last_event_age_ms: None,
        };
        state.apply(&operation, reply.clone());
        assert_eq!(state.inspection.as_ref().map(Vec::len), Some(1));
        assert_eq!((state.subscription, state.capture), (Some(7), Some(42)));
        assert_eq!(state.action(Command::Inspect, None, true, 20)?, None);
        assert!(state.inspection.is_none());

        state.apply(&operation, reply.clone());
        state.action(Command::Read, None, true, 20)?;
        assert!(state.inspection.is_none());
        state.apply(&operation, reply);
        state.apply(&operation, Reply::Unavailable);
        assert!(state.inspection.is_none());
        assert_eq!((state.subscription, state.capture), (Some(7), Some(42)));
        Ok(())
    }
}
