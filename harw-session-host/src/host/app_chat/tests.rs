use super::{Request, capture::{Candidate, Round}, durable::resolve};
use crate::{
    driver::{DriverEvent, EventSink},
    replay::MemoryTranscripts,
};
use harw_protocol::{
    ContentPart, Cursor, TurnEvent, TurnItem,
    items::{AssistantMessageItem, UserMessageItem},
};
use harw_session_store::{RecordKind, TranscriptRecord};
use harw_types::{ItemId, MessagePhase, SessionId, ThreadRef, TurnId};
use jiff::Timestamp;
use std::sync::Arc;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn request() -> Request {
    Request {
        session: SessionId::from_str("session-a"),
        after: Cursor { generation: 3, durable: 5, live: 0 },
        binding: [7; 32],
        key: "message-a".to_owned(),
        prompt: blake3::hash(b"question"),
    }
}

fn answer(id: &str, text: &str) -> TurnItem {
    TurnItem::AssistantMessage(AssistantMessageItem {
        id: ItemId::from_str(id.to_owned()),
        phase: Some(MessagePhase::FinalAnswer),
        content: vec![ContentPart::Text { text: text.to_owned() }],
    })
}

fn prompt() -> TurnItem {
    TurnItem::UserMessage(UserMessageItem {
        id: ItemId::from_str("user-a"),
        content: vec![ContentPart::Text { text: "question".to_owned() }],
        files: Vec::new(),
        file_context: String::new(),
    })
}

fn append(source: &MemoryTranscripts, sequence: u64, item: TurnItem) -> TestResult {
    source.append(TranscriptRecord::new(
        request().session, ThreadRef::from_str("root"), sequence, Timestamp::UNIX_EPOCH,
        RecordKind::Item, serde_json::to_value(item)?,
    ));
    Ok(())
}

struct Discard;
impl EventSink for Discard {
    fn emit(&self, _: DriverEvent) {}
}

fn start(sink: &dyn EventSink, turn: &TurnId) {
    sink.emit(DriverEvent::Turn(TurnEvent::UsageUpdated {
        turn_id: turn.clone(), round: Default::default(), turn_total: Default::default(),
        final_round: true,
    }));
}

fn add(sink: &dyn EventSink, turn: &TurnId, item: TurnItem) {
    sink.emit(DriverEvent::Turn(TurnEvent::ItemAdded { turn_id: turn.clone(), item }));
}

fn finish(sink: &dyn EventSink, turn: &TurnId) {
    sink.emit(DriverEvent::Turn(TurnEvent::TurnCompleted { turn_id: turn.clone(), usage: None }));
}

#[test]
fn last_round_resolves_only_its_exact_durable_item() -> TestResult {
    let turn = TurnId::new();
    let round = Arc::new(Round::default());
    let sink = round.wrap(Arc::new(Discard));
    let source = MemoryTranscripts::new();
    append(&source, 5, prompt())?;
    for (sequence, id) in [(6, "interim"), (7, "final")] {
        start(sink.as_ref(), &turn);
        add(sink.as_ref(), &turn, answer(id, "same"));
        append(&source, sequence, answer(id, "same"))?;
    }
    assert!(round.completed(&turn).is_none());
    finish(sink.as_ref(), &turn);
    let candidate = round.completed(&turn).ok_or("no completed candidate")?;
    append(&source, 8, answer("later", "same"))?;
    let evidence = resolve(&source, &request(), 8, &candidate).ok_or("no confirmed record")?;
    assert_eq!(evidence.turn.as_str(), "replay-7");
    assert_eq!(evidence.before, Cursor { generation: 3, durable: 8, live: 0 });
    assert_eq!(evidence.after, request().after);
    assert_eq!(evidence.message_key, request().key);
    assert_eq!(evidence.send_binding, request().binding);
    assert!(resolve(&source, &request(), 9, &candidate).is_none());
    Ok(())
}

#[test]
fn stale_payload_wrong_prompt_gaps_and_duplicates_fail_closed() -> TestResult {
    let candidate = Candidate::from_item(&answer("answer", "right")).ok_or("invalid fixture")?;
    for (seq, id, text) in [(6, "answer", "wrong"), (6, "another", "right"), (7, "answer", "right")] {
        let source = MemoryTranscripts::new();
        append(&source, 5, prompt())?;
        append(&source, seq, answer(id, text))?;
        assert!(resolve(&source, &request(), seq + 1, &candidate).is_none());
    }
    let source = MemoryTranscripts::new();
    append(&source, 5, prompt())?;
    append(&source, 6, answer("answer", "right"))?;
    let wrong = Request { prompt: blake3::hash(b"different"), ..request() };
    assert!(resolve(&source, &wrong, 7, &candidate).is_none());
    append(&source, 7, answer("answer", "right"))?;
    assert!(resolve(&source, &request(), 8, &candidate).is_none());
    Ok(())
}

#[test]
fn pause_drops_the_answer_and_preserves_the_root() -> TestResult {
    let turn = TurnId::new();
    let round = Arc::new(Round::default());
    let sink = round.wrap(Arc::new(Discard));
    start(sink.as_ref(), &turn);
    add(sink.as_ref(), &turn, answer("interim", "before"));
    for id in [turn.clone(), TurnId::new()] {
        let resumed = Arc::new(round.resume().ok_or("no continuation")?);
        let next = resumed.wrap(Arc::new(Discard));
        if id != turn {
            start(next.as_ref(), &id);
            add(next.as_ref(), &id, answer("wrong", "foreign"));
        }
        finish(next.as_ref(), &id);
        assert!(resumed.completed(&id).is_none());
    }
    Ok(())
}

#[test]
fn replacement_or_multiple_candidates_cannot_confirm() {
    for replacement in [false, true] {
        let turn = TurnId::new();
        let round = Arc::new(Round::default());
        let sink = round.wrap(Arc::new(Discard));
        start(sink.as_ref(), &turn);
        add(sink.as_ref(), &turn, answer("one", "first"));
        if replacement {
            sink.emit(DriverEvent::HistoryReplaced);
        } else {
            add(sink.as_ref(), &turn, answer("two", "second"));
        }
        finish(sink.as_ref(), &turn);
        assert!(round.completed(&turn).is_none());
    }
}

#[test]
fn resumed_leg_needs_a_new_round_and_matching_terminal() -> TestResult {
    let turn = TurnId::new();
    let old = Arc::new(Round::default());
    let sink = old.wrap(Arc::new(Discard));
    start(sink.as_ref(), &turn);
    let resumed = Arc::new(old.resume().ok_or("no continuation")?);
    let next = resumed.wrap(Arc::new(Discard));
    add(sink.as_ref(), &turn, answer("late", "discard"));
    finish(sink.as_ref(), &turn);
    start(next.as_ref(), &turn);
    add(next.as_ref(), &turn, answer("current", "accept"));
    finish(next.as_ref(), &turn);
    assert!(resumed.completed(&TurnId::new()).is_none());
    assert_eq!(resumed.completed(&turn).ok_or("missing answer")?.id.as_str(), "current");
    Ok(())
}
