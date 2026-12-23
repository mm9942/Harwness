//! Reply and progress of the running turn. The live text is provisional and
//! stays in memory. Only the saved history is authoritative, so every end of
//! a reply leads to an ordinary history read. A device has two connections to
//! its assistant, and this view gives way to every command.

use std::{
    num::{NonZeroU16, NonZeroU64},
    pin::{Pin, pin},
    sync::Arc,
    time::Duration,
};

use harw_tui::hosted::personal::{
    LiveView, View,
    slots::{
        Domain,
        live::{self as text, Action, LiveEnd, LiveNotice, LivePhase, LiveUpdate},
    },
};
use harwness_sdk::{
    AssistantLiveCursor, AssistantLiveEvent, AssistantLiveFrame, AssistantLiveProgress,
    AssistantLiveQueue, AssistantStopOutcome, AssistantWithdrawOutcome, LiveTurn,
    RemoteCallErrorKind, RemoteConnectErrorKind, RolloverFailure, SdkError,
};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::MissedTickBehavior,
};
use zeroize::Zeroizing;

use super::super::{
    CHANGED,
    submit::{Ending, Live, Purpose},
};
use super::{Capability, Chat, Command, Handled, Report, Slot, UNAVAILABLE};
use crate::output::Printer;

pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.require(Capability::ReadConversation).is_ok(),
    run: newest,
    ..Slot::HIDDEN
};

type Updates = watch::Sender<LiveUpdate>;

const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
const QUEUE_INTERVAL: Duration = Duration::from_secs(5);

/// A control that arrives after its live view ended repeats nothing. It only
/// shows the saved state.
fn newest(chat: &mut Chat, _: Action) -> Handled<'_> {
    Box::pin(chat.history(None, None, None))
}

/// What a failed call means for the view.
#[derive(Debug, Eq, PartialEq)]
enum Fault {
    /// Only the connection. A new view continues at the last position.
    Lost,
    /// The selection or its access is no longer valid.
    Revoked,
    /// This server cannot serve a live view. Everything else keeps working.
    Broken,
}

fn fault(error: &SdkError) -> Fault {
    use RemoteCallErrorKind as Reply;
    use RemoteConnectErrorKind as Connect;
    match error {
        SdkError::RemoteCall(Reply::Transport | Reply::Busy)
        | SdkError::Rollover(RolloverFailure::Probe) => Fault::Lost,
        SdkError::RemoteCall(
            Reply::AuthorityDenied
            | Reply::AuthorityRevoked
            | Reply::AssistantCoordinatorChanged
            | Reply::AssistantNameChanged
            | Reply::NotFound,
        ) => Fault::Revoked,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error)) => {
            match error.kind() {
                Connect::Unavailable | Connect::Timeout | Connect::Cancelled => Fault::Lost,
                Connect::AuthorityRevoked | Connect::PinMismatch | Connect::UnknownPeer => {
                    Fault::Revoked
                }
                _ => Fault::Broken,
            }
        }
        _ => Fault::Broken,
    }
}

/// The one control that may be under way.
#[derive(Clone, Copy)]
enum Asked {
    Stop(NonZeroU64),
    Withdraw,
}

enum Answer {
    Queue(harwness_sdk::Result<AssistantLiveQueue>),
    Stop(harwness_sdk::Result<AssistantStopOutcome>),
    Withdraw(harwness_sdk::Result<AssistantWithdrawOutcome>),
}

/// Runs beside the waiting read. A dropped call has an unknown outcome and is
/// never repeated.
type Call<'a> = Pin<Box<dyn Future<Output = Answer> + 'a>>;

async fn advance(
    turn: &LiveTurn<'_>,
    after: Option<AssistantLiveCursor>,
) -> harwness_sdk::Result<AssistantLiveProgress> {
    turn.next(after.as_ref()).await
}

async fn answered(call: &mut Option<Call<'_>>) -> Answer {
    match call {
        Some(call) => call.as_mut().await,
        None => std::future::pending().await,
    }
}

/// State of one view over all its connections.
struct Progress<'a> {
    live: &'a mut Live,
    /// Messages of the history page beside the view.
    known: Vec<String>,
    /// Identity of the own running send on the live view.
    own: Option<&'a str>,
    sending: bool,
    started: bool,
    /// `None` is unknown and never the first place.
    position: Option<NonZeroU16>,
    connected: bool,
    asked: Option<Asked>,
    /// Only the saved history can continue.
    missed: bool,
}

impl<'a> Progress<'a> {
    fn new(live: &'a mut Live, known: Vec<String>, purpose: Purpose<'a>) -> Self {
        let (own, sending) = match purpose {
            Purpose::Send { own } => (own, true),
            Purpose::Watch | Purpose::History { .. } => (None, false),
        };
        Self {
            live,
            known,
            own,
            sending,
            started: false,
            position: None,
            connected: false,
            asked: None,
            missed: false,
        }
    }

    fn waits(&self) -> bool {
        self.own.is_some() && !self.started
    }

    /// Adopts frames in order. Returns whether the history has news.
    fn adopt(&mut self, events: &[AssistantLiveEvent]) -> bool {
        let before = self.live.reply.turn();
        let mut news = false;
        for event in events {
            self.live.reply.apply(&event.frame);
            match &event.frame {
                AssistantLiveFrame::Snapshot { head: Some(head) }
                    if !self.known.iter().any(|id| id == head.as_str()) =>
                {
                    self.missed = true;
                    news = true;
                }
                AssistantLiveFrame::Started {
                    request_id: Some(id),
                    ..
                } if self.own == Some(id.as_str()) => {
                    self.started = true;
                    if matches!(self.asked, Some(Asked::Withdraw)) {
                        self.live.notice = Some(LiveNotice::AlreadyStarted);
                    }
                }
                AssistantLiveFrame::Committed { .. } | AssistantLiveFrame::Ended { .. } => {
                    news = true;
                }
                _ => {}
            }
            if let Some(Asked::Stop(turn)) = self.asked
                && self.live.reply.turn() == Some(turn)
            {
                match self.live.reply.end() {
                    Some(LiveEnd::Saved { .. }) => {
                        self.live.notice = Some(LiveNotice::AlreadySaved);
                    }
                    Some(LiveEnd::Stopped) => self.live.notice = Some(LiveNotice::Stopped),
                    _ => {}
                }
            }
        }
        if self.asked.is_none() && before.is_some() && before != self.live.reply.turn() {
            self.live.notice = None;
        }
        // The page beside this view already shows the saved reply.
        if matches!(self.live.reply.end(), Some(LiveEnd::Saved { assistant_message })
            if self.known.iter().any(|id| id == assistant_message.as_str()))
        {
            self.live.reply.clear();
        }
        news
    }

    /// The position is gone, and with it the text that belongs to it.
    fn restart(&mut self) {
        self.live.reply.clear();
        self.live.cursor = None;
        self.missed = true;
    }

    /// Checks one control against the shown state. Until its answer arrives
    /// the outcome counts as unknown.
    fn ask(&mut self, action: Action) -> Option<(Asked, Zeroizing<String>)> {
        if !self.connected || !self.live.control || self.asked.is_some() {
            return None;
        }
        let reply = &self.live.reply;
        let (asked, request, unknown) = match action {
            Action::Open => return None,
            Action::Stop { turn } => {
                let request = reply
                    .request_id()
                    .filter(|_| reply.running() && reply.turn() == Some(turn));
                let Some(request) = request else {
                    self.live.notice = Some(LiveNotice::NotRunning);
                    return None;
                };
                (Asked::Stop(turn), request, LiveNotice::StopUnknown)
            }
            Action::Withdraw => {
                let Some(request) = self.own.filter(|_| !self.started) else {
                    self.live.notice = Some(LiveNotice::AlreadyStarted);
                    return None;
                };
                (Asked::Withdraw, request, LiveNotice::WithdrawUnknown)
            }
        };
        let request = Zeroizing::new(request.to_owned());
        self.live.notice = Some(unknown);
        self.asked = Some(asked);
        Some((asked, request))
    }

    fn settle(&mut self, answer: Answer) {
        let notice = match answer {
            Answer::Queue(queue) => {
                self.position = queue.ok().and_then(|queue| {
                    let own = self.own?;
                    let row = queue.waiting.iter().find(|row| row.request_id == own)?;
                    Some(row.position)
                });
                return;
            }
            Answer::Stop(Ok(AssistantStopOutcome::StoppedBeforeCommit)) => {
                Some(LiveNotice::Stopped)
            }
            Answer::Stop(Ok(AssistantStopOutcome::AlreadyCommitted { .. })) => {
                Some(LiveNotice::AlreadySaved)
            }
            // A frame may already have told how the reply ended.
            Answer::Stop(Ok(AssistantStopOutcome::NotRunning)) => (self.live.notice
                == Some(LiveNotice::StopUnknown))
            .then_some(LiveNotice::NotRunning),
            Answer::Withdraw(Ok(AssistantWithdrawOutcome::Withdrawn)) => {
                Some(LiveNotice::Withdrawn)
            }
            Answer::Withdraw(Ok(AssistantWithdrawOutcome::AlreadyStarted)) => {
                Some(LiveNotice::AlreadyStarted)
            }
            Answer::Stop(_) | Answer::Withdraw(_) => None,
        };
        self.asked = None;
        if notice.is_some() {
            self.live.notice = notice;
        }
    }

    fn update(&self) -> LiveUpdate {
        let reply = &self.live.reply;
        let control = self.connected && self.live.control && self.asked.is_none();
        let phase = if self.connected && self.waits() {
            LivePhase::Waiting {
                position: self.position.map(NonZeroU16::get),
            }
        } else {
            match reply.end() {
                Some(LiveEnd::Saved { .. }) => LivePhase::Saved,
                Some(LiveEnd::Stopped) => LivePhase::Stopped,
                Some(LiveEnd::Failed) => LivePhase::Failed,
                Some(LiveEnd::Refresh) => LivePhase::Reload,
                None if !self.connected && (self.sending || reply.running()) => {
                    LivePhase::Connecting
                }
                None if reply.running() => LivePhase::Writing,
                None if self.missed => LivePhase::Reload,
                None => LivePhase::Idle,
            }
        };
        LiveUpdate {
            phase,
            own: reply.request_id().is_some(),
            turn: reply.turn(),
            text: Arc::new(Zeroizing::new(reply.text().to_owned())),
            gap: reply.gap(),
            can_stop: control && reply.running() && reply.request_id().is_some(),
            can_withdraw: control && self.waits(),
            notice: self.live.notice.filter(|_| self.asked.is_none()),
        }
    }
}

enum Left {
    Fault(Fault),
    History,
}

/// One connection. The waiting read stays open beside a control, because
/// dropping it would end the view.
async fn visit(
    progress: &mut Progress<'_>,
    turn: &LiveTurn<'_>,
    updates: &Updates,
    controls: &mut mpsc::Receiver<Action>,
    until_history: bool,
) -> Left {
    let mut poll = Box::pin(advance(turn, progress.live.cursor.clone()));
    let mut call: Option<Call<'_>> = None;
    let mut queue = tokio::time::interval(QUEUE_INTERVAL);
    queue.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let idle = call.is_none();
        let waits = progress.live.control && progress.waits();
        tokio::select! {
            read = &mut poll => {
                let news = match read {
                    Ok(AssistantLiveProgress::Frames { events, cursor }) => {
                        progress.live.cursor = Some(cursor);
                        progress.adopt(&events)
                    }
                    Ok(AssistantLiveProgress::UseHistory) => {
                        progress.restart();
                        true
                    }
                    Err(error) => return Left::Fault(fault(&error)),
                };
                progress.connected = true;
                if news && until_history {
                    return Left::History;
                }
                poll.set(advance(turn, progress.live.cursor.clone()));
            }
            answer = answered(&mut call) => {
                call = None;
                progress.settle(answer);
            }
            Some(action) = controls.recv(), if idle => {
                if let Some((asked, request)) = progress.ask(action) {
                    call = Some(Box::pin(async move {
                        match asked {
                            Asked::Stop(_) => Answer::Stop(turn.stop(&request).await),
                            Asked::Withdraw => Answer::Withdraw(turn.withdraw(&request).await),
                        }
                    }));
                }
            }
            _ = queue.tick(), if idle && waits => {
                call = Some(Box::pin(async move { Answer::Queue(turn.queue().await) }));
            }
        }
        updates.send_replace(progress.update());
    }
}

/// Only stop and withdraw are answered beside a running view.
fn control(command: Option<Command>) -> Result<Action, Option<Command>> {
    match command {
        Some(Command::Domain(Domain::Live(action @ (Action::Stop { .. } | Action::Withdraw)))) => {
            Ok(action)
        }
        other => Err(other),
    }
}

/// Index of the first message after the last printed one. `None` means that
/// messages in between are missing on this page.
fn unprinted(messages: &[Value], last: Option<&str>) -> Option<usize> {
    let Some(last) = last else {
        return Some(0);
    };
    messages
        .iter()
        .position(|message| message["id"].as_str() == Some(last))
        .map(|index| index + 1)
}

impl Chat {
    /// Follows the running reply until the view is over. It reopens a lost
    /// view at its last position and never sends a message. Dropping it closes
    /// the connection.
    pub(in crate::attach_cmd::hosted::personal) async fn read_live(
        &self,
        live: &mut Live,
        updates: &Updates,
        purpose: Purpose<'_>,
        controls: &mut mpsc::Receiver<Action>,
    ) -> Ending {
        if live.offered == Some(false) || !self.offers(&SLOT) {
            return Ending::Unsupported;
        }
        let until_history = matches!(purpose, Purpose::History { .. });
        let known = match (&self.history, purpose) {
            (_, Purpose::History { last }) => last.map(str::to_owned).into_iter().collect(),
            (Some(page), _) => {
                let rows = page.latest().iter();
                rows.map(|row| row.id.as_str().to_owned()).collect()
            }
            // The page of a named conversation has its own place.
            (None, _) => {
                let page = self.threads.page.iter();
                let rows = page.flat_map(|page| &page.messages);
                rows.map(|row| row.id.as_str().to_owned()).collect()
            }
        };
        let mut progress = Progress::new(live, known, purpose);
        let mut pause = FIRST_PAUSE;
        let thread = self.thread();
        loop {
            updates.send_replace(progress.update());
            if self.verify().await.is_err() {
                return Ending::Revoked;
            }
            let opened = self
                .client
                .open_live_turn(&self.selection, thread.as_ref())
                .await;
            let left = match opened {
                Ok(Some(turn)) => {
                    if self.verify().await.is_err() {
                        return Ending::Revoked;
                    }
                    progress.live.offered = Some(true);
                    progress.live.control = turn.can_control();
                    visit(&mut progress, &turn, updates, controls, until_history).await
                }
                Ok(None) => Left::Fault(Fault::Broken),
                Err(error) => Left::Fault(fault(&error)),
            };
            // A control without an answer keeps its unknown outcome.
            progress.asked = None;
            progress.position = None;
            if std::mem::take(&mut progress.connected) || matches!(left, Left::History) {
                pause = FIRST_PAUSE;
            }
            match left {
                Left::History => return Ending::History,
                Left::Fault(Fault::Lost) => {}
                Left::Fault(Fault::Revoked) => return Ending::Revoked,
                Left::Fault(Fault::Broken) => {
                    progress.live.offered = Some(false);
                    progress.live.control = false;
                    return Ending::Unsupported;
                }
            }
            updates.send_replace(progress.update());
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// Attaches the live view to the newest page of the conversation.
    pub(in crate::attach_cmd::hosted::personal) fn live_stream(
        &mut self,
        view: &mut View,
    ) -> Option<Updates> {
        if !view.latest || self.store.state().current().ok()?.pending.is_some() {
            return None;
        }
        if let Some(notice) = self.live.notice.take() {
            view.status = text::notice_text(self.language, notice).into();
        }
        if self.live.offered == Some(false) || !self.offers(&SLOT) {
            return None;
        }
        // The history was read after this end and replaces the text.
        if self.live.reply.end().is_some() {
            self.live.reply.clear();
        }
        let (sender, updates) = watch::channel(LiveUpdate::default());
        view.live = Some(LiveView {
            updates,
            sending: false,
        });
        Some(sender)
    }

    /// Waits for the next command beside the live view. The command always
    /// wins, and the view is closed before it runs.
    pub(in crate::attach_cmd::hosted::personal) async fn next_live(
        &mut self,
        commands: &mut mpsc::Receiver<Command>,
        updates: Updates,
    ) -> Option<Command> {
        let Some(until) = self.valid_until else {
            return commands.recv().await;
        };
        let mut live = std::mem::take(&mut self.live);
        let (sender, mut controls) = mpsc::channel(1);
        let ended = {
            let read = self.read_live(&mut live, &updates, Purpose::Watch, &mut controls);
            let mut read = pin!(read);
            let mut expired = pin!(tokio::time::sleep_until(until.into()));
            loop {
                tokio::select! {
                    biased;
                    command = commands.recv() => match control(command) {
                        // A second one beside a running one is not queued.
                        Ok(action) => {
                            let _ = sender.try_send(action);
                        }
                        Err(command) => break Ok(command),
                    },
                    () = updates.closed() => break Err(None),
                    () = &mut expired => break Err(None),
                    ending = &mut read => break Err(Some(ending)),
                }
            }
        };
        match ended {
            Ok(command) => {
                self.live = live;
                return command;
            }
            Err(Some(Ending::Revoked)) => {
                self.retire();
                updates.send_replace(LiveUpdate {
                    phase: LivePhase::Revoked,
                    ..LiveUpdate::default()
                });
            }
            Err(_) => {
                live.forget_text();
                self.live = live;
                // The closed stream removes the text from the display.
                drop(updates);
            }
        }
        commands.recv().await
    }

    /// Newest page under fresh permissions. A lost connection is read again a
    /// few times, which changes nothing on the host.
    async fn read_newest(&mut self) -> Result<Report, String> {
        let mut pause = FIRST_PAUSE;
        loop {
            let read = match self.refresh(None).await {
                Ok(_) => {
                    self.selected()?;
                    self.history(None, None, None).await
                }
                Err(error) => Err(error),
            };
            match read {
                Err(error) if error == UNAVAILABLE && pause < Duration::from_secs(8) => {
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                read => return read,
            }
        }
    }

    fn message_line(&self, message: &Value, assistant: &str) -> String {
        let mut line = match message["origin"].as_str() {
            Some("user") => self.label("personal.you", "You").to_owned(),
            Some("initiative") => self.translated(
                "personal.initiative",
                "{name} · Reached out",
                &[("name", assistant)],
            ),
            _ => assistant.to_owned(),
        };
        if let Some(time) = message["recorded_at"].as_str() {
            line.push_str(" · ");
            line.push_str(time);
        }
        if message["truncated"] == true || message["has_more"] == true {
            line.push_str(" · ");
            line.push_str(self.label("personal.truncated", "Truncated"));
        }
        let body = message["text"].as_str().unwrap_or_default();
        line.push_str("  ·  ");
        line.push_str(&body.replace('\n', "\n    "));
        line
    }

    /// Prints the newest page and then every newly saved message once. It
    /// prints no provisional text and sends nothing.
    pub(in crate::attach_cmd::hosted::personal) async fn follow_history(
        &mut self,
        printer: &Printer,
    ) -> Result<(), String> {
        let mut printed: Option<String> = None;
        let mut first = true;
        loop {
            let mut report = self.read_newest().await?;
            self.verify().await?;
            if report.view.expired() {
                return Err(CHANGED.into());
            }
            let messages = report.json["data"]["messages"]
                .as_array()
                .cloned()
                .ok_or(CHANGED)?;
            if std::mem::take(&mut first) {
                report.view.rows.append(&mut report.cli_notes);
                printer.value(&report.view.text(), report.json)?;
            } else {
                let start = unprinted(&messages, printed.as_deref());
                let fresh = &messages[start.unwrap_or(0)..];
                if !fresh.is_empty() {
                    let assistant = self.selected()?.display_name.clone();
                    let gap = start.is_none().then(|| {
                        self.label(
                            "uia_live.history_gap",
                            "Messages are missing here. Load them with history --before.",
                        )
                        .to_owned()
                    });
                    let lines = fresh
                        .iter()
                        .map(|message| self.message_line(message, &assistant));
                    let view = View {
                        rows: gap.into_iter().chain(lines).collect(),
                        ..View::default()
                    };
                    report.json["data"]["gap"] = json!(start.is_none());
                    report.json["data"]["messages"] = json!(fresh);
                    printer.value(&view.text(), report.json)?;
                }
            }
            if let Some(id) = messages.last().and_then(|message| message["id"].as_str()) {
                printed = Some(id.to_owned());
            }
            // The next read needs both connections of this device.
            self.history = None;
            let until = self.valid_until;
            let mut live = std::mem::take(&mut self.live);
            // Nothing is displayed or controlled here.
            let (updates, _) = watch::channel(LiveUpdate::default());
            let (_, mut controls) = mpsc::channel(1);
            let ending = {
                let purpose = Purpose::History {
                    last: printed.as_deref(),
                };
                let read = self.read_live(&mut live, &updates, purpose, &mut controls);
                let expired = async {
                    match until {
                        Some(until) => tokio::time::sleep_until(until.into()).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    ending = read => ending,
                    // Fresh permissions decide about going on.
                    () = expired => Ending::History,
                }
            };
            live.reply.clear();
            self.live = live;
            match ending {
                Ending::History => {}
                Ending::Unsupported => {
                    return Err(self
                        .label(
                            "uia_live.no_follow",
                            "This server has no live view for this device. The history shown above stays valid.",
                        )
                        .into());
                }
                Ending::Revoked => {
                    self.retire();
                    return Err(CHANGED.into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::AssistantLiveEnd;

    fn frames(frames: Vec<AssistantLiveFrame>) -> Vec<AssistantLiveEvent> {
        (1..)
            .filter_map(NonZeroU64::new)
            .zip(frames)
            .map(|(sequence, frame)| AssistantLiveEvent { sequence, frame })
            .collect()
    }

    fn started(turn: NonZeroU64, own: Option<&str>) -> AssistantLiveFrame {
        AssistantLiveFrame::Started {
            turn,
            request_id: own.map(str::to_owned),
        }
    }

    fn saved(turn: NonZeroU64) -> AssistantLiveFrame {
        AssistantLiveFrame::Committed {
            turn,
            user_message: harw_types::ItemId::from_str("question"),
            assistant_message: harw_types::ItemId::from_str("answer"),
        }
    }

    fn sending(live: &mut Live) -> Progress<'_> {
        live.control = true;
        let mut progress = Progress::new(live, Vec::new(), Purpose::Send { own: Some("own") });
        progress.connected = true;
        progress
    }

    const FIRST: NonZeroU64 = NonZeroU64::MIN;

    #[test]
    fn an_own_message_waits_until_its_own_turn_starts() {
        let mut live = Live::default();
        let mut progress = sending(&mut live);
        progress.adopt(&frames(vec![started(FIRST, None)]));
        let update = progress.update();
        assert_eq!(update.phase, LivePhase::Waiting { position: None });
        assert!(update.can_withdraw && !update.can_stop && !update.own);
        progress.settle(Answer::Queue(Ok(AssistantLiveQueue {
            running: true,
            waiting: vec![harwness_sdk::AssistantQueuedMessage {
                request_id: "own".into(),
                position: NonZeroU16::MIN,
            }],
        })));
        let place = LivePhase::Waiting { position: Some(1) };
        assert_eq!(progress.update().phase, place);
        // A failed read makes the place unknown again.
        let lost = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        progress.settle(Answer::Queue(Err(lost)));
        assert_eq!(
            progress.update().phase,
            LivePhase::Waiting { position: None }
        );
        progress.adopt(&frames(vec![
            saved(FIRST),
            started(FIRST.saturating_add(1), Some("own")),
        ]));
        let update = progress.update();
        assert_eq!(update.phase, LivePhase::Writing);
        assert!(update.own && update.can_stop && !update.can_withdraw);
    }

    #[test]
    fn a_control_is_asked_once_and_stays_unknown_without_an_answer() {
        let mut live = Live::default();
        let mut progress = sending(&mut live);
        progress.adopt(&frames(vec![started(FIRST, Some("own"))]));
        let other = FIRST.saturating_add(1);
        assert!(progress.ask(Action::Stop { turn: other }).is_none());
        assert_eq!(progress.live.notice, Some(LiveNotice::NotRunning));
        assert!(progress.ask(Action::Withdraw).is_none());
        assert_eq!(progress.live.notice, Some(LiveNotice::AlreadyStarted));
        assert!(progress.ask(Action::Stop { turn: FIRST }).is_some());
        assert!(progress.ask(Action::Stop { turn: FIRST }).is_none());
        assert!(!progress.update().can_stop && progress.update().notice.is_none());
        let lost = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        progress.settle(Answer::Stop(Err(lost)));
        assert_eq!(progress.update().notice, Some(LiveNotice::StopUnknown));
    }

    #[test]
    fn a_frame_tells_the_outcome_before_the_answer() {
        let mut live = Live::default();
        let mut progress = sending(&mut live);
        progress.adopt(&frames(vec![started(FIRST, Some("own"))]));
        assert!(progress.ask(Action::Stop { turn: FIRST }).is_some());
        progress.adopt(&frames(vec![saved(FIRST)]));
        progress.settle(Answer::Stop(Ok(AssistantStopOutcome::NotRunning)));
        assert_eq!(progress.update().notice, Some(LiveNotice::AlreadySaved));
    }

    #[test]
    fn a_reply_on_the_page_is_not_shown_twice() {
        let mut live = Live::default();
        let known = vec!["answer".to_owned()];
        let mut progress = Progress::new(&mut live, known, Purpose::Watch);
        progress.connected = true;
        assert!(progress.adopt(&frames(vec![started(FIRST, None), saved(FIRST)])));
        let update = progress.update();
        assert_eq!((update.phase, update.turn), (LivePhase::Idle, None));
        // A conversation that went on before the view opened needs its page.
        let head = Some(harw_types::ItemId::from_str("newer"));
        assert!(progress.adopt(&frames(vec![AssistantLiveFrame::Snapshot { head }])));
        assert_eq!(progress.update().phase, LivePhase::Reload);
    }

    #[test]
    fn a_lost_connection_keeps_the_text_and_offers_no_control() {
        let mut live = Live::default();
        let mut progress = sending(&mut live);
        progress.adopt(&frames(vec![
            started(FIRST, Some("own")),
            AssistantLiveFrame::Delta {
                turn: FIRST,
                offset: 0,
                text: "Half".into(),
            },
        ]));
        progress.connected = false;
        let update = progress.update();
        assert_eq!(update.phase, LivePhase::Connecting);
        assert_eq!(update.text.as_str(), "Half");
        assert!(!update.can_stop);
        progress.restart();
        assert!(progress.update().text.is_empty());
        progress.connected = true;
        progress.adopt(&frames(vec![AssistantLiveFrame::Ended {
            turn: FIRST,
            reason: AssistantLiveEnd::RefreshRequired,
        }]));
        assert_eq!(progress.update().phase, LivePhase::Reload);
    }

    #[test]
    fn only_a_lost_connection_is_opened_again() {
        let call = |kind| fault(&SdkError::RemoteCall(kind));
        assert_eq!(call(RemoteCallErrorKind::Transport), Fault::Lost);
        assert_eq!(call(RemoteCallErrorKind::Busy), Fault::Lost);
        assert_eq!(call(RemoteCallErrorKind::AuthorityRevoked), Fault::Revoked);
        assert_eq!(call(RemoteCallErrorKind::AuthorityDenied), Fault::Revoked);
        assert_eq!(call(RemoteCallErrorKind::Protocol), Fault::Broken);
    }

    #[test]
    fn only_messages_after_the_last_printed_one_are_new() {
        let page = [json!({"id": "a"}), json!({"id": "b"})];
        assert_eq!(unprinted(&page, None), Some(0));
        assert_eq!(unprinted(&page, Some("a")), Some(1));
        assert_eq!(unprinted(&page, Some("b")), Some(2));
        assert_eq!(unprinted(&page, Some("older")), None);
    }
}
