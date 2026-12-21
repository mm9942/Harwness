//! Controller for the terminal projection. It retains only typed events
//! within one current observation visit.

use std::{collections::VecDeque, time::Duration};

use harw_protocol::endpoint::{
    CaptureState, DiagnosticEvent, DiagnosticOperation as Op, DiagnosticResult as Reply,
    EndpointDescriptor as Endpoint,
};
use harw_tui::endpoint::{Command, Console, Frame};
use tokio::time::{Instant, sleep, sleep_until};

use super::{client::Client, random_id};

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
            Reply::Busy => "Endpunkt ausgelastet. Bitte später erneut versuchen.".into(),
            Reply::Conflict => "Kennung bereits vergeben.".into(),
            Reply::Unavailable => {
                if matches!(op, Op::Next { .. } | Op::Unsubscribe { .. }) {
                    self.subscription = None;
                }
                if matches!(op, Op::CaptureStatus { .. } | Op::StopCapture { .. }) {
                    self.capture = None;
                }
                "Aktion abgelaufen oder nicht mehr verfügbar.".into()
            }
            _ => "Unerwartete Antwort.".into(),
        };
    }

    fn action(
        &mut self,
        command: Command,
        capture_allowed: bool,
        duration_secs: u16,
    ) -> Result<Option<Op>, String> {
        let after = self.cursor;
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
                Some(Op::StartCapture {
                    id: random_id()?,
                    duration_secs: seconds,
                })
            }
            Command::Stop => self.capture.map(|id| Op::StopCapture { id }),
        })
    }

    async fn request(
        &mut self,
        client: &Client,
        endpoint: &Endpoint,
        op: Op,
    ) -> Result<(), String> {
        let reply = match client.query(endpoint, op.clone()).await {
            Ok(reply) => reply,
            Err(error) => {
                let (Op::StartCapture { id, .. } | Op::StopCapture { id }) = op else {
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
    seconds: u16,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(endpoint.remaining_secs));
    let mut state = State::default();
    state
        .request(client, endpoint, Op::Snapshot { after: 0 })
        .await?;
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
                notice: &state.notice,
            })
            .map_err(|_| FAILED)?;
        let command = screen.input().map_err(|_| FAILED)?;
        let op = if let Some(command) = command {
            if command == Command::Quit {
                break;
            }
            let duration = seconds.min(remaining.saturating_sub(1).max(1));
            state.action(command, endpoint.allow_capture, duration)?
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
            state.request(client, endpoint, op.clone()).await?;
            ready = Instant::now() + Duration::from_millis(300);
            if matches!(op, Op::Next { .. } | Op::Subscribe { .. }) {
                next_fetch = Instant::now() + Duration::from_secs(1);
            } else if matches!(op, Op::StartCapture { .. } | Op::CaptureStatus { .. }) {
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
        assert_eq!(state.action(Command::Confirm, true, 20)?, None);
        state.action(Command::Review, false, 20)?;
        assert_eq!(state.review, None);
        state.action(Command::Review, true, 20)?;
        assert_eq!(state.action(Command::Confirm, true, 10)?, None);
        assert_eq!(state.review, None);
        state.capture = Some(42);
        state.subscription = Some(7);
        assert_eq!(
            state.action(Command::Follow, true, 20)?,
            Some(Op::Unsubscribe { id: 7 })
        );
        assert_eq!(
            state.action(Command::Stop, true, 20)?,
            Some(Op::StopCapture { id: 42 })
        );
        Ok(())
    }
}
