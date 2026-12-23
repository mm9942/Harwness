//! Reply and progress of the running turn. The text is provisional: it is no
//! receipt, notice or unread item, and the saved history replaces it. Types
//! that carry it have no `Debug`.

use std::{num::NonZeroU64, sync::Arc};

use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantLiveEnd, AssistantLiveFrame, MAX_ASSISTANT_LIVE_BUFFER_BYTES,
    MAX_ASSISTANT_LIVE_DELTA_BYTES,
};
use harw_types::ItemId;
use zeroize::{Zeroize, Zeroizing};

use super::super::clean;
use crate::i18n::{tr_args_for, tr_for};

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// Ends exactly this shown reply, never a job.
    Stop {
        turn: NonZeroU64,
    },
    /// Takes the own waiting message out of the queue.
    Withdraw,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_live.title", "Live reply")
}

/// How the shown turn ended.
pub enum LiveEnd {
    /// The saved history contains this reply.
    Saved {
        assistant_message: ItemId,
    },
    Stopped,
    /// It is certain that no reply was saved.
    Failed,
    /// Only the saved history can tell.
    Refresh,
}

/// The newest turn of one live view. Frames are placed by turn and byte
/// offset, so a repeated frame adds nothing.
#[derive(Default)]
pub struct LiveReply {
    turn: Option<LiveTurnText>,
}

struct LiveTurnText {
    id: NonZeroU64,
    /// Only known for a message of this device.
    request_id: Option<Zeroizing<String>>,
    text: Zeroizing<String>,
    /// Byte offset after `text`. `None` before the first text of this turn.
    next: Option<u32>,
    gap: bool,
    end: Option<LiveEnd>,
}

impl LiveTurnText {
    fn new(id: NonZeroU64) -> Self {
        Self {
            id,
            request_id: None,
            // Reserved once, so that growing leaves no unwiped copy behind.
            text: Zeroizing::new(String::with_capacity(
                MAX_ASSISTANT_LIVE_BUFFER_BYTES + MAX_ASSISTANT_LIVE_DELTA_BYTES,
            )),
            next: None,
            gap: false,
            end: None,
        }
    }

    fn delta(&mut self, offset: u32, text: &str) {
        let end = u32::try_from(text.len())
            .ok()
            .and_then(|length| offset.checked_add(length));
        let (None, Some(end)) = (&self.end, end) else {
            return;
        };
        let fresh = match self.next {
            None => {
                self.gap |= offset > 0;
                Some(text)
            }
            Some(next) if end <= next => return,
            Some(next) if offset <= next => usize::try_from(next - offset)
                .ok()
                .and_then(|known| text.get(known..)),
            Some(_) => None,
        };
        if fresh.is_none() {
            self.text.zeroize();
            self.gap = true;
        }
        self.text.push_str(fresh.unwrap_or(text));
        self.next = Some(end);
        self.bound();
    }

    fn resume_at(&mut self, offset: u32) {
        if self.end.is_none() {
            self.text.zeroize();
            self.gap = true;
            self.next = Some(offset);
        }
    }

    /// Keeps the newest text only, as the host does.
    fn bound(&mut self) {
        let Some(mut cut) = self
            .text
            .len()
            .checked_sub(MAX_ASSISTANT_LIVE_BUFFER_BYTES)
            .filter(|cut| *cut > 0)
        else {
            return;
        };
        while !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        self.text.drain(..cut);
        self.gap = true;
    }

    fn finish(&mut self, end: LiveEnd) {
        if self.end.is_none() {
            self.end = Some(end);
        }
    }
}

impl LiveReply {
    /// Adopts one frame of the current view.
    pub fn apply(&mut self, frame: &AssistantLiveFrame) {
        match frame {
            AssistantLiveFrame::Snapshot { .. } => self.clear(),
            AssistantLiveFrame::Started { turn, request_id } => {
                let current = self.entry(*turn);
                if current.request_id.is_none() {
                    current.request_id = request_id.clone().map(Zeroizing::new);
                }
            }
            AssistantLiveFrame::Delta { turn, offset, text } => {
                self.entry(*turn).delta(*offset, text);
            }
            AssistantLiveFrame::Gap {
                turn,
                resume_offset,
            } => self.entry(*turn).resume_at(*resume_offset),
            AssistantLiveFrame::Committed {
                turn,
                assistant_message,
                ..
            } => self.entry(*turn).finish(LiveEnd::Saved {
                assistant_message: assistant_message.clone(),
            }),
            AssistantLiveFrame::Ended { turn, reason } => self.entry(*turn).finish(match reason {
                AssistantLiveEnd::Stopped => LiveEnd::Stopped,
                AssistantLiveEnd::Failed { .. } => LiveEnd::Failed,
                AssistantLiveEnd::RefreshRequired => LiveEnd::Refresh,
            }),
        }
    }

    fn entry(&mut self, id: NonZeroU64) -> &mut LiveTurnText {
        if self.turn.as_ref().is_some_and(|turn| turn.id != id) {
            self.turn = None;
        }
        self.turn.get_or_insert_with(|| LiveTurnText::new(id))
    }

    /// Ends the shown turn with the outcome of its own send. The later frame
    /// of this end then changes nothing.
    pub fn conclude(&mut self, end: LiveEnd) {
        if let Some(turn) = &mut self.turn {
            turn.finish(end);
        }
    }

    /// Drops all provisional text.
    pub fn clear(&mut self) {
        self.turn = None;
    }

    #[must_use]
    pub fn turn(&self) -> Option<NonZeroU64> {
        self.turn.as_ref().map(|turn| turn.id)
    }

    /// Names an own message for stop. It is no receipt and never displayed.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        let turn = self.turn.as_ref()?;
        turn.request_id.as_ref().map(|id| id.as_str())
    }

    #[must_use]
    pub fn text(&self) -> &str {
        self.turn.as_ref().map_or("", |turn| turn.text.as_str())
    }

    /// Whether text before [`Self::text`] is missing.
    #[must_use]
    pub fn gap(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.gap)
    }

    #[must_use]
    pub fn end(&self) -> Option<&LiveEnd> {
        self.turn.as_ref()?.end.as_ref()
    }

    /// Whether a reply is being written now.
    #[must_use]
    pub fn running(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.end.is_none())
    }
}

/// What the display reports about the reply or the own waiting message.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LivePhase {
    #[default]
    Idle,
    Connecting,
    /// `None` is an unknown position, never the first one.
    Waiting {
        position: Option<u16>,
    },
    Writing,
    Saved,
    Stopped,
    Failed,
    /// Only the saved history can continue.
    Reload,
    /// No live text beside a running send.
    Unavailable,
    Revoked,
}

/// The true outcome of one stop or withdraw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveNotice {
    Stopped,
    AlreadySaved,
    NotRunning,
    StopUnknown,
    Withdrawn,
    AlreadyStarted,
    WithdrawUnknown,
}

/// One replace-only state of the live view.
#[derive(Clone, Default)]
pub struct LiveUpdate {
    pub phase: LivePhase,
    /// The shown turn answers a message of this device.
    pub own: bool,
    pub turn: Option<NonZeroU64>,
    pub text: Arc<Zeroizing<String>>,
    pub gap: bool,
    pub can_stop: bool,
    pub can_withdraw: bool,
    pub notice: Option<LiveNotice>,
}

/// Kind of one display line, for its style.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveLine {
    Label,
    Gap,
    Text,
    State,
    Key,
}

#[must_use]
pub fn notice_text(language: UiLanguage, notice: LiveNotice) -> &'static str {
    let (key, english) = match notice {
        LiveNotice::Stopped => ("uia_live.stopped", "Reply stopped. Running jobs continue."),
        LiveNotice::AlreadySaved => (
            "uia_live.already_saved",
            "Too late to stop. The reply is already saved.",
        ),
        LiveNotice::NotRunning => ("uia_live.not_running", "This reply is no longer running."),
        LiveNotice::StopUnknown => (
            "uia_live.stop_unknown",
            "It is unclear whether the reply was stopped. Check the history.",
        ),
        LiveNotice::Withdrawn => ("uia_live.withdrawn", "Message withdrawn before it started."),
        LiveNotice::AlreadyStarted => {
            ("uia_live.already_started", "The reply has already started.")
        }
        LiveNotice::WithdrawUnknown => (
            "uia_live.withdraw_unknown",
            "It is unclear whether the message was withdrawn. Check the history.",
        ),
    };
    tr_for(language, key, english)
}

/// `None` where the phase says nothing. Beside a running send the driver
/// loads the history itself, so no key is named for it.
fn phase_text(language: UiLanguage, phase: LivePhase, sending: bool) -> Option<String> {
    let (key, english) = match phase {
        LivePhase::Idle | LivePhase::Revoked => return None,
        LivePhase::Saved | LivePhase::Reload if sending => return None,
        LivePhase::Waiting {
            position: Some(position),
        } => {
            return Some(tr_args_for(
                language,
                "uia_live.waiting",
                "Waiting · position {position}",
                &[("position", &position.to_string())],
            ));
        }
        LivePhase::Waiting { position: None } => {
            ("uia_live.waiting_unknown", "Waiting · position unknown")
        }
        LivePhase::Connecting => ("uia_live.connecting", "Connecting to the live reply…"),
        LivePhase::Writing => ("uia_live.writing", "Reply is being written · not saved yet"),
        LivePhase::Saved => ("uia_live.saved", "Reply saved · F5 loads the history"),
        LivePhase::Stopped => return Some(notice_text(language, LiveNotice::Stopped).to_owned()),
        LivePhase::Failed => ("uia_live.failed", "No reply was saved. Check the history."),
        LivePhase::Reload => (
            "uia_live.reload",
            "The live reply has to start again · F5 loads the history",
        ),
        LivePhase::Unavailable => (
            "uia_live.unavailable",
            "Live text unavailable. Your message is still being sent.",
        ),
    };
    Some(tr_for(language, key, english).to_owned())
}

/// Display lines of one update in order. `sending` means an own send runs.
#[must_use]
pub fn lines(language: UiLanguage, update: &LiveUpdate, sending: bool) -> Vec<(LiveLine, String)> {
    let mut lines = Vec::new();
    if update.turn.is_some() {
        let label = if update.own {
            title(language)
        } else {
            tr_for(
                language,
                "uia_live.other_device",
                "Reply to a message from another device",
            )
        };
        lines.push((LiveLine::Label, label.to_owned()));
    }
    if update.gap {
        let gap = tr_for(
            language,
            "uia_live.gap",
            "An earlier part is missing here. The saved history shows the full reply.",
        );
        lines.push((LiveLine::Gap, gap.to_owned()));
    }
    if !update.text.is_empty() {
        lines.push((LiveLine::Text, clean(&update.text)));
    }
    let state = phase_text(language, update.phase, sending);
    let notice = update.notice.map(|notice| notice_text(language, notice));
    let notice = notice.filter(|notice| state.as_deref() != Some(*notice));
    if let Some(state) = state {
        lines.push((LiveLine::State, state));
    }
    if let Some(notice) = notice {
        lines.push((LiveLine::State, notice.to_owned()));
    }
    let key = if update.can_withdraw {
        Some((
            "uia_live.withdraw_key",
            "Ctrl+X Take the message out of the queue",
        ))
    } else if update.can_stop {
        Some((
            "uia_live.stop_key",
            "Ctrl+X Stop the reply · Running jobs continue",
        ))
    } else if !sending && matches!(update.phase, LivePhase::Stopped | LivePhase::Failed) {
        Some(("uia_live.history_key", "F5 loads the saved history"))
    } else {
        None
    };
    if let Some((key, english)) = key {
        lines.push((LiveLine::Key, tr_for(language, key, english).to_owned()));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: NonZeroU64 = NonZeroU64::MIN;

    fn started(turn: NonZeroU64, request_id: Option<&str>) -> AssistantLiveFrame {
        AssistantLiveFrame::Started {
            turn,
            request_id: request_id.map(str::to_owned),
        }
    }

    fn delta(offset: u32, text: &str) -> AssistantLiveFrame {
        AssistantLiveFrame::Delta {
            turn: FIRST,
            offset,
            text: text.into(),
        }
    }

    fn read(frames: &[AssistantLiveFrame]) -> LiveReply {
        let mut reply = LiveReply::default();
        for frame in frames {
            reply.apply(frame);
        }
        reply
    }

    #[test]
    fn repeated_text_appears_once() {
        let mut reply = read(&[
            started(FIRST, Some("own")),
            delta(0, "Hallo "),
            delta(6, "du"),
        ]);
        for frame in [started(FIRST, None), delta(0, "Hallo "), delta(4, "o du")] {
            reply.apply(&frame);
        }
        assert_eq!(reply.text(), "Hallo du");
        reply.apply(&delta(6, "du da"));
        assert_eq!(reply.text(), "Hallo du da");
        assert_eq!(reply.request_id(), Some("own"));
        assert!(!reply.gap() && reply.running());
    }

    #[test]
    fn an_overlap_inside_a_character_is_a_gap() {
        // The three bytes read so far end inside the two bytes of 'ü'.
        let reply = read(&[delta(0, "abc"), delta(2, "üx")]);
        assert_eq!(reply.text(), "üx");
        assert!(reply.gap());
    }

    #[test]
    fn missing_text_is_reported_and_never_joined() {
        // The first text after a cursor may start anywhere.
        let joined = read(&[delta(7, "Rest")]);
        assert_eq!((joined.text(), joined.gap()), ("Rest", true));
        assert_eq!(joined.request_id(), None);

        let jumped = read(&[delta(0, "Anfang"), delta(20, "Ende")]);
        assert_eq!((jumped.text(), jumped.gap()), ("Ende", true));

        let mut lost = read(&[
            delta(0, "Anfang"),
            AssistantLiveFrame::Gap {
                turn: FIRST,
                resume_offset: 20,
            },
        ]);
        assert_eq!((lost.text(), lost.gap()), ("", true));
        lost.apply(&delta(20, "Ende"));
        assert_eq!(lost.text(), "Ende");
        lost.apply(&delta(u32::MAX, "Überlauf"));
        assert_eq!(lost.text(), "Ende");
    }

    #[test]
    fn an_ended_turn_takes_no_text_and_a_new_one_replaces_it() {
        let mut reply = read(&[
            started(FIRST, Some("own")),
            delta(0, "Text"),
            AssistantLiveFrame::Committed {
                turn: FIRST,
                user_message: ItemId::from_str("question"),
                assistant_message: ItemId::from_str("answer"),
            },
            delta(4, " danach"),
            AssistantLiveFrame::Ended {
                turn: FIRST,
                reason: AssistantLiveEnd::Stopped,
            },
        ]);
        assert_eq!(reply.text(), "Text");
        assert!(
            matches!(reply.end(), Some(LiveEnd::Saved { assistant_message })
            if assistant_message.as_str() == "answer")
        );
        reply.apply(&started(FIRST.saturating_add(1), None));
        assert!(reply.running() && reply.text().is_empty());
        assert_eq!(reply.request_id(), None);
        reply.apply(&AssistantLiveFrame::Snapshot { head: None });
        assert_eq!(reply.turn(), None);
    }

    #[test]
    fn the_text_stays_bounded_at_a_character() {
        let part = "ü".repeat(MAX_ASSISTANT_LIVE_DELTA_BYTES / 2);
        let mut reply = read(&[delta(0, "a")]);
        let mut offset = 1;
        for _ in 0..=MAX_ASSISTANT_LIVE_BUFFER_BYTES / part.len() {
            reply.apply(&delta(offset, &part));
            offset += u32::try_from(part.len()).unwrap_or(u32::MAX);
        }
        assert!(reply.gap());
        assert!(reply.text().len() <= MAX_ASSISTANT_LIVE_BUFFER_BYTES);
        assert!(reply.text().chars().all(|ch| ch == 'ü'));
    }

    #[test]
    fn unknown_positions_and_foreign_control_characters_are_shown_honestly() {
        let update = |position| LiveUpdate {
            phase: LivePhase::Waiting { position },
            turn: Some(FIRST),
            text: Arc::new(Zeroizing::new("a\x1b]52;c\x07\nb".into())),
            can_withdraw: true,
            ..LiveUpdate::default()
        };
        let text = |position| {
            lines(UiLanguage::English, &update(position), true)
                .into_iter()
                .map(|(_, line)| line)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let unknown = text(None);
        assert!(unknown.contains("position unknown") && !unknown.contains('0'));
        assert!(unknown.contains("another device") && unknown.contains("\nb"));
        assert!(!unknown.contains(['\x1b', '\x07']));
        assert!(text(Some(2)).contains("position 2"));
    }

    /// A stop never ends a job, and every wording has to say so.
    #[test]
    fn every_stop_text_mentions_running_jobs() {
        for (language, jobs) in [
            (UiLanguage::English, "jobs continue"),
            (UiLanguage::German, "Aufträge laufen weiter"),
        ] {
            let update = LiveUpdate {
                phase: LivePhase::Writing,
                can_stop: true,
                ..LiveUpdate::default()
            };
            let lines = lines(language, &update, false);
            assert!(lines.iter().any(|(_, line)| line.contains(jobs)));
            assert!(notice_text(language, LiveNotice::Stopped).contains(jobs));
        }
    }
}
