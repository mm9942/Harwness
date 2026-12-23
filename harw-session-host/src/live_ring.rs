//! Bounded live buffer of the running turn (PL-65 §3.4 step 2).
//!
//! Every live frame of a session gets a monotonic live index. On re-attach
//! the host asks the ring for everything from the client's `cursor.live`:
//! if the ring still holds that position, the deltas are replayed from
//! there ([`LiveRing::since`]); otherwise the host sends one
//! [`SessionFrame::Snapshot`] with the text accumulated so far
//! ([`LiveRing::snapshot`]) and continues live.
//!
//! Bounds: the ring keeps at most `max_frames` frames and `max_bytes` of
//! serialized frame JSON; the oldest frames are evicted first. The
//! accumulated snapshot text is capped at [`MAX_SNAPSHOT_TEXT_BYTES`] and
//! keeps the tail.
//!
//! Index overflow: the live index is a `u32` that never wraps. Once it
//! reaches `u32::MAX` the ring can no longer hand out unique indices; it then
//! stops buffering (fail closed): every `since` below `u32::MAX` answers
//! `None`, so the host falls back to a snapshot. Four billion frames in one
//! process are not reachable in practice, but the path must not panic.

use std::collections::VecDeque;
use std::time::Instant;

use harw_protocol::endpoint::{DiagnosticStage, Observed, ProviderClass};
use harw_protocol::items::TurnItem;
use harw_protocol::session_wire::MAX_VISIBLE_REASONING_BYTES;
use harw_protocol::{SessionFrame, TurnEvent};
use harw_types::TurnId;

/// Default frame cap of a ring.
pub const DEFAULT_MAX_FRAMES: usize = 4096;

/// Default byte cap (serialized frame JSON) of a ring.
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Cap of the accumulated assistant text a snapshot carries (tail kept).
pub const MAX_SNAPSHOT_TEXT_BYTES: usize = 1024 * 1024;

/// Provider milestones kept for a running diagnostic capture.
const MAX_MILESTONES: usize = 8;

/// A closed diagnostic value with the time it was seen.
#[derive(Clone, Copy, Debug)]
struct Seen<T> {
    value: T,
    at: Instant,
    /// Cleared once the turn or model round it belongs to has ended.
    current: bool,
}

impl<T> Seen<T> {
    fn new(value: T, at: Instant) -> Self {
        Self {
            value,
            at,
            current: true,
        }
    }

    fn observed(self, now: Instant) -> Observed<T> {
        let age = now.saturating_duration_since(self.at).as_millis();
        let age_ms = u64::try_from(age).unwrap_or(u64::MAX);
        let value = self.value;
        if self.current {
            Observed::Known { value, age_ms }
        } else {
            Observed::Stale { value, age_ms }
        }
    }
}

/// One buffered frame with its live index and serialized size.
#[derive(Debug)]
struct Slot {
    index: u32,
    bytes: usize,
    frame: SessionFrame,
}

/// Bounded live buffer of one session's running turn.
#[derive(Debug)]
pub struct LiveRing {
    max_frames: usize,
    max_bytes: usize,
    slots: VecDeque<Slot>,
    /// Sum of `Slot::bytes` over `slots`.
    bytes: usize,
    /// Next live index to hand out (saturates at `u32::MAX`).
    next: u32,
    /// Oldest live index `since` can still answer. Everything below was
    /// evicted or belongs to an earlier turn.
    floor: u32,
    turn: Option<TurnId>,
    /// First terminal frame for this turn, even if its payload is evicted.
    terminal_index: Option<u32>,
    assistant_text: String,
    reasoning_seen: bool,
    reasoning_text: String,
    context_round: Option<(u32, TurnEvent)>,
    context_compaction: Option<(u32, TurnEvent)>,
    stage: Option<Seen<DiagnosticStage>>,
    provider_stage: Option<Seen<DiagnosticStage>>,
    provider_class: Option<Seen<ProviderClass>>,
    /// The latest provider milestones, numbered across turns.
    milestones: VecDeque<(u64, DiagnosticStage)>,
    milestone_count: u64,
}

impl Default for LiveRing {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAMES, DEFAULT_MAX_BYTES)
    }
}

impl LiveRing {
    /// Empty ring with the given limits.
    pub fn new(max_frames: usize, max_bytes: usize) -> Self {
        Self {
            max_frames,
            max_bytes,
            slots: VecDeque::new(),
            bytes: 0,
            next: 0,
            floor: 0,
            turn: None,
            terminal_index: None,
            assistant_text: String::new(),
            reasoning_seen: false,
            reasoning_text: String::new(),
            context_round: None,
            context_compaction: None,
            stage: None,
            provider_stage: None,
            provider_class: None,
            milestones: VecDeque::new(),
            milestone_count: 0,
        }
    }

    /// Start a new turn: drop buffered frames and accumulated text, remember
    /// the turn id. The live index counter is not reset (monotonic per ring).
    pub fn begin_turn(&mut self, turn_id: TurnId) {
        self.clear_frames();
        self.assistant_text.clear();
        self.reasoning_seen = false;
        self.reasoning_text.clear();
        self.context_round = None;
        self.context_compaction = None;
        self.turn = Some(turn_id);
        self.terminal_index = None;
        self.retire_provider();
        self.stage = Some(Seen::new(DiagnosticStage::TurnStarted, Instant::now()));
    }

    /// Append a frame and return its live index.
    ///
    /// Accumulates the `AssistantDelta` text of the current turn since the
    /// last stored assistant item and notes that reasoning was seen. Evicts
    /// the oldest frames while over `max_frames` or `max_bytes` (the new frame
    /// itself too, if it alone is too large).
    pub fn push(&mut self, frame: SessionFrame) -> u32 {
        self.accumulate(&frame);
        if let SessionFrame::Turn(
            TurnEvent::TurnCompleted { turn_id, .. }
            | TurnEvent::TurnFailed { turn_id, .. }
            | TurnEvent::TurnAborted { turn_id },
        ) = &frame
            && self.turn.as_ref() == Some(turn_id)
        {
            self.terminal_index.get_or_insert(self.next);
        }
        if self.next == u32::MAX {
            // Saturated: no unique index left. Stop buffering so every
            // earlier position falls back to a snapshot.
            self.clear_frames();
            return u32::MAX;
        }
        let index = self.next;
        self.next = self.next.saturating_add(1);
        let bytes = serde_json::to_vec(&frame).map_or(0, |json| json.len());
        self.bytes = self.bytes.saturating_add(bytes);
        self.slots.push_back(Slot {
            index,
            bytes,
            frame,
        });
        self.evict();
        index
    }

    /// Frames with index `>= live`, ascending, each with its index.
    ///
    /// `None` when `live` is older than the oldest retained position
    /// (evicted, or from before [`Self::begin_turn`]); the caller then sends
    /// a snapshot. `Some(empty)` when `live >= next_index()`.
    pub fn since(&self, live: u32) -> Option<Vec<(u32, SessionFrame)>> {
        if live < self.floor {
            return None;
        }
        Some(
            self.slots
                .iter()
                .filter(|slot| slot.index >= live)
                .map(|slot| (slot.index, slot.frame.clone()))
                .collect(),
        )
    }

    /// The driver sent a model request for the active turn. `class` is `None`
    /// if the driver cannot tell where the model runs. This is an observation
    /// only and takes no live index.
    pub fn provider_requested(&mut self, class: Option<ProviderClass>) {
        if self.turn.is_none() || self.is_finished() {
            return;
        }
        let now = Instant::now();
        self.milestone(DiagnosticStage::ProviderRequestStarted, now);
        self.provider_class = class.map(|class| Seen::new(class, now));
    }

    pub(crate) fn diagnostic_stage(&self, now: Instant) -> Observed<DiagnosticStage> {
        self.stage
            .map_or(Observed::Unknown, |seen| seen.observed(now))
    }

    pub(crate) fn provider_stage(&self, now: Instant) -> Observed<DiagnosticStage> {
        self.provider_stage
            .map_or(Observed::Unknown, |seen| seen.observed(now))
    }

    pub(crate) fn provider_class(&self, now: Instant) -> Observed<ProviderClass> {
        self.provider_class
            .map_or(Observed::Unknown, |seen| seen.observed(now))
    }

    /// How many provider milestones were seen so far, and the latest of them.
    pub(crate) fn milestones(&self) -> (u64, Vec<(u64, DiagnosticStage)>) {
        (
            self.milestone_count,
            self.milestones.iter().copied().collect(),
        )
    }

    /// Project only a closed progress stage. Never clone or release the
    /// underlying payload, child identity, tool name, arguments or result.
    pub(crate) fn diagnostic_progress(&self) -> Option<DiagnosticStage> {
        match &self.slots.back()?.frame {
            SessionFrame::Turn(TurnEvent::AssistantDelta { .. }) => {
                Some(DiagnosticStage::AnswerProgress)
            }
            SessionFrame::Turn(TurnEvent::ReasoningDelta { .. }) => {
                Some(DiagnosticStage::ReasoningProgress)
            }
            SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                Some(DiagnosticStage::TurnCompleted)
            }
            SessionFrame::Turn(TurnEvent::TurnAborted { .. }) => Some(DiagnosticStage::TurnAborted),
            SessionFrame::Turn(TurnEvent::TurnFailed { .. }) => Some(DiagnosticStage::TurnFailed),
            _ => None,
        }
    }

    /// Whether this turn published a terminal event ahead of driver settlement.
    pub(crate) fn is_finished(&self) -> bool {
        self.terminal_index.is_some()
    }

    /// The original terminal frame and cursor index, if still within the replay budget.
    pub(crate) fn terminal_frame(&self) -> Option<(u32, &SessionFrame)> {
        let index = self.terminal_index?;
        self.slots
            .iter()
            .find(|slot| slot.index == index)
            .map(|slot| (index, &slot.frame))
    }

    /// Snapshot while the current turn is still producing output: the text
    /// since the last stored assistant item, which the durable replay delivers.
    pub fn snapshot(&self) -> Option<SessionFrame> {
        if self.is_finished() {
            return None;
        }
        self.turn.as_ref().map(|turn_id| SessionFrame::Snapshot {
            turn_id: turn_id.clone(),
            assistant_text: self.assistant_text.clone(),
            reasoning_collapsed: self.reasoning_seen,
            reasoning_text: (!self.reasoning_text.is_empty()).then(|| self.reasoning_text.clone()),
        })
    }

    /// Latest redacted observations for the active snapshot, in their original order.
    pub(crate) fn snapshot_context(&self) -> impl Iterator<Item = SessionFrame> + '_ {
        let mut observations = [
            self.context_round.as_ref(),
            self.context_compaction.as_ref(),
        ];
        observations.sort_by_key(|event| event.map(|(index, _)| *index));
        observations
            .into_iter()
            .flatten()
            .map(|(_, event)| SessionFrame::Turn(event.clone()))
    }

    /// Turn ended: clear buffered frames, keep the counter, no active turn.
    pub fn end_turn(&mut self) {
        self.clear_frames();
        self.assistant_text.clear();
        self.reasoning_seen = false;
        self.reasoning_text.clear();
        self.context_round = None;
        self.context_compaction = None;
        self.turn = None;
        self.terminal_index = None;
        self.retire_provider();
        self.stage = None;
    }

    /// Live index the next pushed frame gets.
    pub fn next_index(&self) -> u32 {
        self.next
    }

    /// Number of buffered frames.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether no frame is buffered.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Turn the ring is buffering, if any.
    pub fn active_turn(&self) -> Option<&TurnId> {
        self.turn.as_ref()
    }

    /// Drop every buffered frame; only positions from `next` on stay valid.
    fn clear_frames(&mut self) {
        self.slots.clear();
        self.bytes = 0;
        self.floor = self.next;
    }

    fn evict(&mut self) {
        while self.slots.len() > self.max_frames || self.bytes > self.max_bytes {
            let Some(slot) = self.slots.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(slot.bytes);
            self.floor = slot.index.saturating_add(1);
        }
    }

    /// The next turn may use another provider. The milestones stay, because a
    /// response often ends right before its turn does.
    fn retire_provider(&mut self) {
        if let Some(seen) = &mut self.provider_stage {
            seen.current = false;
        }
        if let Some(seen) = &mut self.provider_class {
            seen.current = false;
        }
    }

    fn milestone(&mut self, stage: DiagnosticStage, now: Instant) {
        self.provider_stage = Some(Seen::new(stage, now));
        self.milestone_count = self.milestone_count.saturating_add(1);
        self.milestones.push_back((self.milestone_count, stage));
        if self.milestones.len() > MAX_MILESTONES {
            self.milestones.pop_front();
        }
    }

    /// Note only which kind of event the unfinished active turn produced.
    fn mark(&mut self, frame: &SessionFrame) {
        let SessionFrame::Turn(event) = frame else {
            return;
        };
        let (turn_id, stage) = match event {
            TurnEvent::AssistantDelta { turn_id, .. } => {
                (turn_id, Some(DiagnosticStage::AnswerProgress))
            }
            TurnEvent::ReasoningDelta { turn_id, .. } => {
                (turn_id, Some(DiagnosticStage::ReasoningProgress))
            }
            TurnEvent::UsageUpdated { turn_id, .. } => (turn_id, None),
            TurnEvent::TurnCompleted { turn_id, .. } => {
                (turn_id, Some(DiagnosticStage::TurnCompleted))
            }
            TurnEvent::TurnAborted { turn_id } => (turn_id, Some(DiagnosticStage::TurnAborted)),
            TurnEvent::TurnFailed { turn_id, .. } => (turn_id, Some(DiagnosticStage::TurnFailed)),
            _ => return,
        };
        if self.turn.as_ref() != Some(turn_id) || self.is_finished() {
            return;
        }
        let now = Instant::now();
        if let Some(stage) = stage {
            self.stage = Some(Seen::new(stage, now));
        }
        match event {
            TurnEvent::UsageUpdated {
                final_round: true, ..
            } => {
                self.milestone(DiagnosticStage::ProviderStreamFinished, now);
                // The shown progress belongs to a model round that ended. A
                // tool may be running now.
                if let Some(seen) = &mut self.stage {
                    seen.current = false;
                }
            }
            TurnEvent::AssistantDelta { .. }
            | TurnEvent::ReasoningDelta { .. }
            | TurnEvent::UsageUpdated { .. }
                if self.provider_stage.is_none_or(|seen| {
                    !seen.current || seen.value != DiagnosticStage::ProviderFirstByte
                }) =>
            {
                self.milestone(DiagnosticStage::ProviderFirstByte, now);
            }
            _ => {}
        }
    }

    fn accumulate(&mut self, frame: &SessionFrame) {
        self.mark(frame);
        let Some(active) = self.turn.as_ref() else {
            return;
        };
        match frame {
            SessionFrame::Turn(event @ TurnEvent::ContextUpdated { turn_id, .. })
                if turn_id == active =>
            {
                self.context_round = Some((self.next, event.clone()));
            }
            SessionFrame::Turn(TurnEvent::CompactionApplied {
                turn_id: Some(turn_id),
                items_before,
                items_after,
                tokens_before,
                tokens_after,
                summarized,
                elided_results,
                ..
            }) if turn_id == active => {
                self.context_compaction = Some((
                    self.next,
                    TurnEvent::CompactionApplied {
                        turn_id: Some(turn_id.clone()),
                        reason: "retained context compaction".into(),
                        items_before: *items_before,
                        items_after: *items_after,
                        tokens_before: *tokens_before,
                        tokens_after: *tokens_after,
                        summarized: *summarized,
                        elided_results: *elided_results,
                    },
                ));
            }
            SessionFrame::Turn(TurnEvent::AssistantDelta { turn_id, text })
                if turn_id == active =>
            {
                self.assistant_text.push_str(text);
                trim_to_tail(&mut self.assistant_text, MAX_SNAPSHOT_TEXT_BYTES);
            }
            SessionFrame::Turn(TurnEvent::ReasoningDelta { turn_id, text })
                if turn_id == active =>
            {
                self.reasoning_seen = true;
                self.reasoning_text.push_str(text);
                trim_to_tail(&mut self.reasoning_text, MAX_VISIBLE_REASONING_BYTES);
            }
            // The item is stored before it is announced, so the durable replay
            // already delivers this text; a snapshot must not repeat it.
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id,
                item: TurnItem::AssistantMessage(_),
            }) if turn_id == active => {
                self.assistant_text.clear();
                self.reasoning_text.clear();
            }
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id,
                item: TurnItem::Reasoning(_),
            }) if turn_id == active => self.reasoning_text.clear(),
            _ => {}
        }
    }
}

/// Keep at most `cap` bytes of `text`, dropping the head and cutting on a
/// char boundary (the result may be a few bytes shorter than `cap`).
fn trim_to_tail(text: &mut String, cap: usize) {
    let Some(mut cut) = text.len().checked_sub(cap) else {
        return;
    };
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut = cut.saturating_add(1);
    }
    text.drain(..cut);
}

#[cfg(test)]
mod tests {
    use harw_protocol::SessionEvent;
    use harw_protocol::items::{AssistantMessageItem, ReasoningItem};
    use harw_types::ItemId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn turn(id: &str) -> TestResult<TurnId> {
        Ok(TurnId::try_from_str(id)?)
    }

    fn delta(turn_id: &TurnId, text: &str) -> SessionFrame {
        SessionFrame::Turn(TurnEvent::AssistantDelta {
            turn_id: turn_id.clone(),
            text: text.into(),
        })
    }

    fn indices(frames: &[(u32, SessionFrame)]) -> Vec<u32> {
        frames.iter().map(|(index, _)| *index).collect()
    }

    fn snapshot_parts(ring: &LiveRing) -> TestResult<(TurnId, String, bool)> {
        match ring.snapshot() {
            Some(SessionFrame::Snapshot {
                turn_id,
                assistant_text,
                reasoning_collapsed,
                ..
            }) => Ok((turn_id, assistant_text, reasoning_collapsed)),
            other => Err(format!("expected snapshot, got {other:?}").into()),
        }
    }

    #[test]
    fn active_snapshot_carries_only_the_current_turns_visible_reasoning() -> TestResult {
        let mut ring = LiveRing::default();
        let active = turn("active")?;
        let stale = turn("stale")?;
        ring.begin_turn(active.clone());
        for (turn_id, text) in [
            (active.clone(), "Visible "),
            (stale, "not active"),
            (active, "text"),
        ] {
            ring.push(SessionFrame::Turn(TurnEvent::ReasoningDelta {
                turn_id,
                text: text.into(),
            }));
        }
        assert!(matches!(
            ring.snapshot(),
            Some(SessionFrame::Snapshot { reasoning_text: Some(ref text), .. }) if text == "Visible text"
        ));
        ring.begin_turn(turn("next")?);
        assert!(matches!(
            ring.snapshot(),
            Some(SessionFrame::Snapshot {
                reasoning_text: None,
                ..
            })
        ));
        Ok(())
    }

    fn usage(turn_id: &TurnId, final_round: bool) -> SessionFrame {
        SessionFrame::Turn(TurnEvent::UsageUpdated {
            turn_id: turn_id.clone(),
            round: harw_types::TokenUsage::default(),
            turn_total: harw_types::TokenUsage::default(),
            final_round,
        })
    }

    fn stages(ring: &LiveRing) -> Vec<DiagnosticStage> {
        ring.milestones()
            .1
            .into_iter()
            .map(|(_, stage)| stage)
            .collect()
    }

    #[test]
    fn a_model_round_leaves_one_milestone_per_phase() -> TestResult {
        use DiagnosticStage::{ProviderFirstByte, ProviderRequestStarted, ProviderStreamFinished};
        let mut ring = LiveRing::default();
        let current = turn("current")?;
        ring.provider_requested(Some(ProviderClass::Local));
        assert_eq!(ring.milestones(), (0, Vec::new()));
        ring.begin_turn(current.clone());
        let started = Instant::now();
        assert!(matches!(
            ring.diagnostic_stage(started),
            Observed::Known {
                value: DiagnosticStage::TurnStarted,
                ..
            }
        ));
        assert_eq!(ring.provider_stage(started), Observed::Unknown);

        ring.provider_requested(Some(ProviderClass::Remote));
        assert_eq!(ring.next_index(), 0);
        ring.push(usage(&current, false));
        ring.push(delta(&current, "a"));
        ring.push(delta(&current, "b"));
        assert_eq!(stages(&ring), [ProviderRequestStarted, ProviderFirstByte]);
        assert!(matches!(
            ring.diagnostic_stage(Instant::now()),
            Observed::Known {
                value: DiagnosticStage::AnswerProgress,
                ..
            }
        ));

        ring.push(usage(&current, true));
        let now = Instant::now();
        assert_eq!(
            stages(&ring),
            [
                ProviderRequestStarted,
                ProviderFirstByte,
                ProviderStreamFinished
            ]
        );
        assert!(matches!(
            ring.diagnostic_stage(now),
            Observed::Stale {
                value: DiagnosticStage::AnswerProgress,
                ..
            }
        ));
        assert!(matches!(
            ring.provider_stage(now),
            Observed::Known {
                value: ProviderStreamFinished,
                ..
            }
        ));
        assert!(matches!(
            ring.provider_class(now),
            Observed::Known {
                value: ProviderClass::Remote,
                ..
            }
        ));
        ring.provider_requested(None);
        assert_eq!(ring.provider_class(now), Observed::Unknown);
        Ok(())
    }

    #[test]
    fn provider_observations_turn_stale_with_their_turn() -> TestResult {
        let mut ring = LiveRing::default();
        let first = turn("first")?;
        ring.begin_turn(first.clone());
        ring.provider_requested(Some(ProviderClass::Local));
        ring.push(delta(&first, "a"));
        ring.push(delta(&turn("foreign")?, "b"));
        let stale = |ring: &LiveRing| {
            let now = Instant::now();
            matches!(ring.provider_stage(now), Observed::Stale { .. })
                && matches!(ring.provider_class(now), Observed::Stale { .. })
        };
        assert!(!stale(&ring));
        ring.push(usage(&first, true));
        ring.push(SessionFrame::Turn(TurnEvent::TurnAborted {
            turn_id: first.clone(),
        }));
        let kept = ring.milestones();
        assert_eq!(kept.0, 3);
        ring.push(delta(&first, "late"));
        ring.provider_requested(None);
        assert!(matches!(
            ring.diagnostic_stage(Instant::now()),
            Observed::Known {
                value: DiagnosticStage::TurnAborted,
                ..
            }
        ));
        ring.end_turn();
        assert!(stale(&ring));
        assert_eq!(ring.milestones(), kept);
        assert_eq!(ring.diagnostic_stage(Instant::now()), Observed::Unknown);
        ring.begin_turn(turn("second")?);
        assert!(stale(&ring));
        ring.push(delta(&first, "foreign"));
        assert_eq!(ring.milestones(), kept);
        Ok(())
    }

    #[test]
    fn milestones_are_bounded_while_their_count_rises() -> TestResult {
        let mut ring = LiveRing::default();
        let current = turn("current")?;
        ring.begin_turn(current.clone());
        for _ in 0..10 {
            ring.push(delta(&current, "a"));
            ring.push(usage(&current, true));
        }
        let (count, kept) = ring.milestones();
        assert_eq!(count, 20);
        assert_eq!(kept.len(), MAX_MILESTONES);
        assert_eq!(kept.first().map(|(number, _)| *number), Some(13));
        assert_eq!(kept.last().map(|(number, _)| *number), Some(20));
        Ok(())
    }

    #[test]
    fn indices_are_monotonic_across_turns() -> TestResult {
        let mut ring = LiveRing::default();
        let t1 = turn("t-1")?;
        let t2 = turn("t-2")?;
        ring.begin_turn(t1.clone());
        assert_eq!(ring.push(delta(&t1, "a")), 0);
        assert_eq!(ring.push(delta(&t1, "b")), 1);
        ring.end_turn();
        ring.begin_turn(t2.clone());
        assert_eq!(ring.push(delta(&t2, "c")), 2);
        assert_eq!(ring.next_index(), 3);
        Ok(())
    }

    #[test]
    fn since_within_ring_replays_from_position() -> TestResult {
        let mut ring = LiveRing::default();
        let t = turn("t-1")?;
        ring.begin_turn(t.clone());
        for text in ["a", "b", "c", "d"] {
            ring.push(delta(&t, text));
        }
        let frames = ring.since(2).ok_or("position 2 retained")?;
        assert_eq!(indices(&frames), vec![2, 3]);
        let all = ring.since(0).ok_or("position 0 retained")?;
        assert_eq!(indices(&all), vec![0, 1, 2, 3]);
        Ok(())
    }

    #[test]
    fn since_after_eviction_is_none() -> TestResult {
        let mut ring = LiveRing::new(2, DEFAULT_MAX_BYTES);
        let t = turn("t-1")?;
        ring.begin_turn(t.clone());
        for text in ["a", "b", "c", "d"] {
            ring.push(delta(&t, text));
        }
        assert_eq!(ring.len(), 2);
        assert!(ring.since(0).is_none());
        assert!(ring.since(1).is_none());
        let frames = ring.since(2).ok_or("position 2 retained")?;
        assert_eq!(indices(&frames), vec![2, 3]);
        Ok(())
    }

    #[test]
    fn since_before_begin_turn_is_none() -> TestResult {
        let mut ring = LiveRing::default();
        let t1 = turn("t-1")?;
        let t2 = turn("t-2")?;
        ring.begin_turn(t1.clone());
        ring.push(delta(&t1, "a"));
        ring.begin_turn(t2.clone());
        assert!(ring.since(0).is_none());
        let frames = ring.since(1).ok_or("fresh turn position")?;
        assert!(frames.is_empty());
        Ok(())
    }

    #[test]
    fn since_future_position_is_empty() -> TestResult {
        let mut ring = LiveRing::default();
        let t = turn("t-1")?;
        ring.begin_turn(t.clone());
        ring.push(delta(&t, "a"));
        let at_head = ring.since(ring.next_index()).ok_or("head position")?;
        assert!(at_head.is_empty());
        let future = ring.since(1000).ok_or("future position")?;
        assert!(future.is_empty());
        Ok(())
    }

    #[test]
    fn snapshot_accumulates_deltas_of_current_turn_only() -> TestResult {
        let mut ring = LiveRing::default();
        assert!(ring.snapshot().is_none());
        let t1 = turn("t-1")?;
        let t2 = turn("t-2")?;
        ring.begin_turn(t1.clone());
        ring.push(delta(&t1, "old "));
        ring.push(delta(&t1, "text"));
        let (id, text, reasoning) = snapshot_parts(&ring)?;
        assert_eq!(
            (id, text.as_str(), reasoning),
            (t1.clone(), "old text", false)
        );

        ring.begin_turn(t2.clone());
        ring.push(delta(&t2, "Hello, "));
        ring.push(delta(&t1, "stale"));
        ring.push(SessionFrame::Turn(TurnEvent::ReasoningDelta {
            turn_id: t2.clone(),
            text: "thinking".into(),
        }));
        ring.push(delta(&t2, "world"));
        let (id, text, reasoning) = snapshot_parts(&ring)?;
        assert_eq!(id, t2);
        assert_eq!(text, "Hello, world");
        assert!(reasoning);
        Ok(())
    }

    #[test]
    fn snapshot_text_restarts_after_a_stored_assistant_item() -> TestResult {
        let mut ring = LiveRing::default();
        let current = turn("current")?;
        let added = |turn_id: &TurnId, item| {
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id: turn_id.clone(),
                item,
            })
        };
        let assistant = || {
            TurnItem::AssistantMessage(AssistantMessageItem {
                id: ItemId::new(),
                content: Vec::new(),
                phase: None,
            })
        };
        ring.begin_turn(current.clone());
        ring.push(delta(&current, "one"));
        ring.push(added(&turn("foreign")?, assistant()));
        assert_eq!(snapshot_parts(&ring)?.1, "one");

        ring.push(added(&current, assistant()));
        assert_eq!(snapshot_parts(&ring)?.1, "");
        ring.push(delta(&current, "two"));
        assert_eq!(snapshot_parts(&ring)?.1, "two");

        ring.push(added(
            &current,
            TurnItem::Reasoning(ReasoningItem {
                id: ItemId::new(),
                summary_text: Vec::new(),
                raw_content: Vec::new(),
            }),
        ));
        assert_eq!(snapshot_parts(&ring)?.1, "two");
        Ok(())
    }

    #[test]
    fn terminal_event_prevents_snapshot_even_after_ring_eviction() -> TestResult {
        let mut ring = LiveRing::new(1, DEFAULT_MAX_BYTES);
        let current = turn("current")?;
        ring.begin_turn(current.clone());
        ring.push(SessionFrame::Turn(TurnEvent::TurnAborted {
            turn_id: turn("foreign")?,
        }));
        assert!(
            ring.snapshot().is_some(),
            "a foreign terminal event ended the turn"
        );

        let terminal = ring.push(SessionFrame::Turn(TurnEvent::TurnAborted {
            turn_id: current.clone(),
        }));
        assert_eq!(
            ring.terminal_frame().map(|(index, _)| index),
            Some(terminal)
        );
        assert!(ring.snapshot().is_none());

        ring.push(delta(&current, "late output"));
        assert!(ring.terminal_frame().is_none());
        assert!(
            ring.snapshot().is_none(),
            "eviction restored a terminal turn"
        );

        ring.end_turn();
        assert!(!ring.is_finished());
        ring.begin_turn(turn("next")?);
        assert!(ring.snapshot().is_some());
        Ok(())
    }

    #[test]
    fn snapshot_keeps_the_current_redacted_context_after_ring_eviction() -> TestResult {
        let mut ring = LiveRing::new(1, DEFAULT_MAX_BYTES);
        let current = turn("context-current")?;
        let prior = turn("context-prior")?;
        let round = |turn_id, used_tokens| {
            SessionFrame::Turn(TurnEvent::ContextUpdated {
                turn_id,
                used_tokens,
                window_tokens: 8192,
                history_items_dropped: 0,
                estimated_next_tokens: None,
                threshold_tokens: None,
                reserve_tokens: None,
                diagnostics: None,
            })
        };
        ring.begin_turn(current.clone());
        ring.push(round(current.clone(), 42));
        ring.push(SessionFrame::Turn(TurnEvent::CompactionApplied {
            turn_id: Some(current.clone()),
            reason: "source-specific details".into(),
            items_before: 5,
            items_after: 2,
            tokens_before: Some(50),
            tokens_after: Some(20),
            summarized: true,
            elided_results: 0,
        }));
        ring.push(round(prior, 99));
        ring.push(delta(&current, "visible"));

        assert!(ring.since(0).is_none());
        let observations: Vec<_> = ring.snapshot_context().collect();
        assert!(matches!(observations.as_slice(), [
            SessionFrame::Turn(TurnEvent::ContextUpdated { used_tokens: 42, .. }),
            SessionFrame::Turn(TurnEvent::CompactionApplied { reason, items_after: 2, .. }),
        ] if reason == "retained context compaction"));
        ring.end_turn();
        assert_eq!(ring.snapshot_context().count(), 0);
        Ok(())
    }

    #[test]
    fn snapshot_text_is_capped_on_char_boundary() {
        let mut text = "aé".repeat(4);
        trim_to_tail(&mut text, 4);
        assert!(text.len() <= 4);
        assert!(text.ends_with('é'));
        let mut short = String::from("abc");
        trim_to_tail(&mut short, 10);
        assert_eq!(short, "abc");
    }

    #[test]
    fn byte_cap_evicts_oldest_frames() -> TestResult {
        let t = turn("t-1")?;
        let one = serde_json::to_vec(&delta(&t, "0123456789"))?.len();
        let mut ring = LiveRing::new(DEFAULT_MAX_FRAMES, one * 2);
        ring.begin_turn(t.clone());
        for text in ["0123456789", "abcdefghij", "ABCDEFGHIJ"] {
            ring.push(delta(&t, text));
        }
        assert_eq!(ring.len(), 2);
        assert!(ring.since(0).is_none());
        let frames = ring.since(1).ok_or("position 1 retained")?;
        assert_eq!(indices(&frames), vec![1, 2]);
        Ok(())
    }

    #[test]
    fn end_turn_clears_frames_and_turn() -> TestResult {
        let mut ring = LiveRing::default();
        let t = turn("t-1")?;
        ring.begin_turn(t.clone());
        ring.push(delta(&t, "a"));
        ring.push(SessionFrame::Session(SessionEvent::TurnStarted {
            session_id: harw_types::SessionId::try_from_str("s-1")?,
            turn_id: t.clone(),
        }));
        assert_eq!(ring.active_turn(), Some(&t));
        ring.end_turn();
        assert!(ring.is_empty());
        assert!(ring.active_turn().is_none());
        assert!(ring.snapshot().is_none());
        assert_eq!(ring.next_index(), 2);
        assert!(ring.since(0).is_none());
        let frames = ring.since(2).ok_or("head position")?;
        assert!(frames.is_empty());
        Ok(())
    }
}
