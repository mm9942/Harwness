use super::*;
use crate::{
    test_support::{TestError, TestResult},
    workbench::assistant::Notebook,
};

const TOPIC: &str = "rail";

fn work(id: &str) -> WorkId {
    WorkId::from_str(id)
}

fn at(second: i64) -> TestResult<Timestamp> {
    Ok(Timestamp::from_second(second)?)
}

fn book() -> Notebook {
    Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
        b"one",
    )))
}

fn content(hypotheses: &[(&str, &str)]) -> TopicContent {
    TopicContent {
        title: "Rail strike".into(),
        objective: "Find out\nif trains run".into(),
        questions: vec!["Which lines?".into()],
        hypotheses: hypotheses
            .iter()
            .map(|(id, statement)| HypothesisText {
                id: work(id),
                statement: (*statement).into(),
            })
            .collect(),
        baseline: None,
        gaps: vec![],
        next_review_at: None,
        stopping: vec!["Trip is over".into()],
    }
}

fn save(hypotheses: &[(&str, &str)]) -> TopicChange {
    TopicChange::Save {
        content: content(hypotheses),
    }
}

fn review(id: &str, status: HypothesisStatus, reason: &str) -> TopicChange {
    TopicChange::Review {
        hypothesis: work(id),
        status,
        reason: reason.into(),
    }
}

fn evidence(hypothesis: &str, run: &str, found: bool) -> TopicChange {
    TopicChange::AddEvidence {
        hypothesis: Some(work(hypothesis)),
        stance: Some(Stance::For),
        schedule: work("watch"),
        run: work(run),
        source: found.then(|| ObservedSource {
            digest: ContentDigest::of(run.as_bytes()),
            url: "https://example.org/rail".into(),
            observed_at: Timestamp::UNIX_EPOCH,
        }),
    }
}

fn suggestion(status: HypothesisStatus) -> HypothesisUpdate {
    HypothesisUpdate {
        hypothesis: work("h1"),
        status,
        reason: "Two operators confirm it".into(),
        source_work: work("work:1"),
    }
}

fn change(
    book: &mut Notebook,
    expected: u64,
    change: TopicChange,
    second: i64,
) -> TestResult<TopicReceipt> {
    book.change_topic(&work(TOPIC), expected, change, at(second)?)
        .map_err(|error| TestError::Unexpected(error.to_string()))
}

fn refusal(book: &mut Notebook, expected: u64, change: TopicChange) -> TestResult<TopicRefusal> {
    match book.change_topic(&work(TOPIC), expected, change, at(500)?) {
        Err(error) => Ok(error),
        Ok(receipt) => Err(TestError::Unexpected(format!("{receipt:?}"))),
    }
}

fn topic(book: &Notebook) -> TestResult<&ResearchTopic> {
    book.topics()
        .get(&work(TOPIC))
        .ok_or(TestError::Missing("topic"))
}

fn first(book: &Notebook) -> TestResult<&Hypothesis> {
    topic(book)?
        .hypotheses
        .first()
        .ok_or(TestError::Missing("hypothesis"))
}

/// Two competing explanations at revision 1.
fn created() -> TestResult<Notebook> {
    let mut book = book();
    let both = save(&[("h1", "It is called off"), ("h2", "It takes place")]);
    change(&mut book, 0, both, 1)?;
    Ok(book)
}

#[test]
fn an_older_notebook_loads_and_stays_byte_identical_without_topics() -> TestResult {
    let old = serde_json::to_string(&book())?;
    assert!(!old.contains("topics"));
    let loaded: Notebook = serde_json::from_str(&old)?;
    assert!(loaded.topics().is_empty());
    assert_eq!(serde_json::to_string(&loaded)?, old);

    let stored = serde_json::to_string(&created()?)?;
    let loaded: Notebook = serde_json::from_str(&stored)?;
    assert_eq!(loaded.topics().iter().count(), 1);
    assert_eq!(serde_json::to_string(&loaded)?, stored);
    Ok(())
}

#[test]
fn a_repeated_command_has_no_second_effect() -> TestResult {
    let mut book = created()?;
    let both = || save(&[("h1", "It is called off"), ("h2", "It takes place")]);
    let one = || save(&[("h1", "It is called off")]);
    assert!(change(&mut book, 0, both(), 2)?.replay);
    assert_eq!(
        refusal(&mut book, 0, one())?,
        TopicRefusal::Conflict { current: Some(1) }
    );
    assert!(!change(&mut book, 1, one(), 3)?.replay);
    let late = change(&mut book, 0, both(), 4)?;
    assert!(late.replay);
    assert_eq!((late.revision, late.current_revision), (1, 2));
    let topic = topic(&book)?;
    assert_eq!((topic.hypotheses.len(), topic.updated_at), (1, at(3)?));

    let missing = book.change_topic(&work("other"), 1, one(), at(5)?);
    assert_eq!(missing, Err(TopicRefusal::Conflict { current: None }));
    let invalid = book.change_topic(&work("../rail"), 0, one(), at(5)?);
    assert!(matches!(invalid, Err(TopicRefusal::Refused(_))));
    Ok(())
}

#[test]
fn saving_text_keeps_a_reviewed_status_and_asks_for_a_new_review() -> TestResult {
    let mut book = created()?;
    let decided = review("h1", HypothesisStatus::Weakened, "Talks were resumed");
    change(&mut book, 1, decided, 2)?;
    let without = refusal(&mut book, 2, save(&[("h2", "It takes place")]))?;
    assert!(matches!(without, TopicRefusal::Refused(_)));
    change(&mut book, 2, save(&[("h1", "It is called off")]), 3)?;
    assert!(!first(&book)?.needs_review());

    change(&mut book, 3, save(&[("h1", "It is postponed")]), 4)?;
    let row = first(&book)?;
    assert_eq!(row.decision.status, HypothesisStatus::Weakened);
    assert!(row.needs_review() && topic(&book)?.needs_review());
    let confirmed = review("h1", HypothesisStatus::Weakened, "Still open talks");
    change(&mut book, 4, confirmed, 5)?;
    assert!(!topic(&book)?.needs_review());
    Ok(())
}

#[test]
fn a_proposal_never_changes_the_status_before_a_review() -> TestResult {
    let mut book = created()?;
    let mut propose = |expected, update, second| -> TestResult<_> {
        Ok(book.propose_update(&work(TOPIC), expected, update, at(second)?))
    };
    let offered = suggestion(HypothesisStatus::Supported);
    let receipt = propose(1, offered.clone(), 2)?;
    assert!(receipt.is_ok_and(|receipt| !receipt.replay));
    let repeated = propose(1, offered.clone(), 3)?;
    assert!(repeated.is_ok_and(|receipt| receipt.replay && receipt.current_revision == 2));
    let mut unknown = offered;
    unknown.hypothesis = work("h9");
    assert!(matches!(
        propose(2, unknown, 3)?,
        Err(TopicRefusal::Refused(_))
    ));
    let row = first(&book)?;
    assert!(row.needs_review() && !row.reviewed() && row.history.is_empty());
    assert_eq!(row.decision.status, HypothesisStatus::Open);
    assert!(
        row.proposal
            .as_ref()
            .is_some_and(|row| row.status == HypothesisStatus::Supported)
    );
    // Its hypothesis stays until the owner decided.
    let without = refusal(&mut book, 2, save(&[("h2", "It takes place")]))?;
    assert!(matches!(without, TopicRefusal::Refused(_)));

    let declined = review("h1", HypothesisStatus::Open, "One source is not enough");
    change(&mut book, 2, declined, 4)?;
    let row = first(&book)?;
    assert!(!row.needs_review() && row.reviewed());
    assert_eq!(row.decision.status, HypothesisStatus::Open);
    Ok(())
}

#[test]
fn the_history_is_bounded_and_newest_first() -> TestResult {
    let mut book = created()?;
    for step in 1..=6_i64 {
        let status = if step % 2 == 0 {
            HypothesisStatus::Supported
        } else {
            HypothesisStatus::Weakened
        };
        let decided = review("h1", status, &format!("Step {step}"));
        // The clock goes back once and must not reorder anything.
        let second = if step == 4 { 1 } else { 10 * step };
        change(&mut book, step.unsigned_abs(), decided, second)?;
    }
    let row = first(&book)?;
    let reasons = row
        .history
        .iter()
        .map(|step| step.reason.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(row.decision.reason.as_deref(), Some("Step 6"));
    assert_eq!(
        reasons,
        [
            Some("Step 5"),
            Some("Step 4"),
            Some("Step 3"),
            Some("Step 2")
        ]
    );
    assert!(row.history.is_sorted_by(|a, b| a.at >= b.at));
    Ok(())
}

#[test]
fn lost_evidence_is_marked_once_and_reopens_only_a_review() -> TestResult {
    let mut book = created()?;
    change(&mut book, 1, evidence("h1", "one", true), 2)?;
    change(&mut book, 2, evidence("h2", "two", true), 3)?;
    let decided = review("h1", HypothesisStatus::Supported, "The operator confirms it");
    change(&mut book, 3, decided, 4)?;
    let available = |_: &WorkId, _: &WorkId| Availability::Available;
    book.settle_topic_evidence(at(5)?, available);
    let same = topic(&book)?;
    assert_eq!((same.revision, same.updated_at), (4, at(4)?));

    let lost = |schedule: &WorkId, run: &WorkId| {
        if schedule.as_str() == "watch" && run.as_str() == "one" {
            Availability::Withdrawn
        } else {
            Availability::Expired
        }
    };
    book.settle_topic_evidence(at(6)?, lost);
    let settled = topic(&book)?.clone();
    assert_eq!((settled.revision, settled.updated_at), (5, at(6)?));
    let marks = settled
        .evidence
        .iter()
        .map(|row| (row.state, row.url.is_some()))
        .collect::<Vec<_>>();
    assert_eq!(
        marks,
        [
            (Availability::Withdrawn, false),
            (Availability::Expired, true)
        ]
    );
    let open = settled
        .hypotheses
        .iter()
        .map(Hypothesis::needs_review)
        .collect::<Vec<_>>();
    assert_eq!(open, [true, false]);
    assert_eq!(
        first(&book)?.decision.status,
        HypothesisStatus::Supported,
        "only the owner changes a status"
    );
    // Neither a repeated check nor a returned run changes anything again.
    book.settle_topic_evidence(at(7)?, lost);
    book.settle_topic_evidence(at(8)?, available);
    assert_eq!(topic(&book)?, &settled);
    Ok(())
}

#[test]
fn a_closed_topic_accepts_only_a_new_state() -> TestResult {
    let mut book = created()?;
    let id = work(TOPIC);
    assert!(book.topic_for_run(&id).is_some());
    let state = |state| TopicChange::SetState { state };
    change(&mut book, 1, state(TopicState::Paused), 2)?;
    assert!(book.topic_for_run(&id).is_none());
    let offered = suggestion(HypothesisStatus::Supported);
    let paused = book.propose_update(&id, 2, offered.clone(), at(3)?);
    assert!(matches!(paused, Err(TopicRefusal::Refused(_))));
    change(&mut book, 2, state(TopicState::Closed), 3)?;
    assert!(book.topic_for_run(&id).is_none());
    for refused in [
        save(&[("h1", "It is called off"), ("h2", "It takes place")]),
        review("h1", HypothesisStatus::Rejected, "Too late"),
        evidence("h1", "one", true),
    ] {
        assert!(matches!(
            refusal(&mut book, 3, refused)?,
            TopicRefusal::Refused(_)
        ));
    }
    assert!(book.propose_update(&id, 3, offered, at(4)?).is_err());
    change(&mut book, 3, state(TopicState::Active), 5)?;
    assert!(book.topic_for_run(&id).is_some());
    Ok(())
}

#[test]
fn a_refused_change_leaves_everything_as_it_was() -> TestResult {
    let mut book = created()?;
    change(&mut book, 1, evidence("h1", "one", true), 2)?;
    let before = topic(&book)?.clone();
    let mut sided = evidence("h1", "two", true);
    if let TopicChange::AddEvidence { stance, .. } = &mut sided {
        *stance = None;
    }
    for refused in [
        // The same run cannot count twice for one hypothesis.
        evidence("h1", "one", true),
        evidence("h1", "two", false),
        evidence("h9", "two", true),
        sided,
        review("h1", HypothesisStatus::Supported, "two\nlines"),
        save(&[("h1", "One"), ("h1", "Twice"), ("h2", "Two")]),
        save(&[("h2", "It takes place")]),
    ] {
        assert!(matches!(
            refusal(&mut book, 2, refused)?,
            TopicRefusal::Refused(_)
        ));
        assert_eq!(topic(&book)?, &before);
    }
    // The run is gone, but the recorded command still has its answer.
    assert!(change(&mut book, 1, evidence("h1", "one", false), 9)?.replay);
    assert_eq!(topic(&book)?, &before);
    Ok(())
}

#[test]
fn topics_and_evidence_are_bounded() -> TestResult {
    let mut book = created()?;
    for (index, expected) in (0..MAX_EVIDENCE).zip(1..) {
        let run = format!("r{index}");
        change(&mut book, expected, evidence("h1", &run, true), 2)?;
    }
    let revision = topic(&book)?.revision;
    let refused = refusal(&mut book, revision, evidence("h1", "more", true))?;
    assert!(matches!(refused, TopicRefusal::Refused(_)));

    for index in 1..MAX_TOPICS {
        let id = work(&format!("t{index}"));
        assert!(book.change_topic(&id, 0, save(&[]), at(3)?).is_ok());
    }
    let full = book.change_topic(&work("last"), 0, save(&[]), at(4)?);
    assert!(matches!(full, Err(TopicRefusal::Refused(_))));
    assert_eq!(book.topics().iter().count(), MAX_TOPICS);
    Ok(())
}

fn offer(book: &mut Notebook, expected: u64, run: &str) -> TestResult<TopicReceipt> {
    let mut update = suggestion(HypothesisStatus::Supported);
    update.source_work = work(run);
    book.propose_update(&work(TOPIC), expected, update, at(20)?)
        .map_err(crate::test_support::ctx("offer"))
}

fn assessment(book: &Notebook) -> TestResult<EvidenceReview> {
    topic(book)?
        .evidence_review(&work("h1"))
        .ok_or(TestError::Missing("evidence review"))
}

#[test]
fn evidence_loss_marks_pending_context_without_guessing_the_survey() -> TestResult {
    let mut book = created()?;
    change(&mut book, 1, evidence("h1", "measurement", true), 2)?;
    change(&mut book, 2, evidence("h2", "survey", true), 3)?;
    offer(&mut book, 3, "survey")?;
    let mut before = first(&book)?.clone();
    book.settle_topic_evidence(at(21)?, |_, run| match run.as_str() {
        "survey" => Availability::Withdrawn,
        _ => Availability::Available,
    });
    assert_eq!(first(&book)?, &before);
    book.settle_topic_evidence(at(22)?, |_, _| Availability::Expired);
    before.reopened = true;
    assert_eq!(first(&book)?, &before);
    let stored = serde_json::to_vec(&book)?;
    let mut book: Notebook = serde_json::from_slice(&stored)?;
    assert!(offer(&mut book, 3, "survey")?.replay);
    book.settle_topic_evidence(at(23)?, |_, _| Availability::Available);
    assert_eq!(serde_json::to_vec(&book)?, stored);
    let view = assessment(&book)?;
    assert_eq!((view.supporting, view.opposing, view.expired), (0, 0, 1));
    assert_eq!(view.reviewed_status, None);
    assert_eq!(view.suggested_status, Some(HypothesisStatus::Supported));
    assert!(view.reopened);
    offer(&mut book, 6, "survey")?;
    assert!(first(&book)?.reopened);
    offer(&mut book, 7, "replacement")?;
    assert!(!first(&book)?.reopened && first(&book)?.needs_review());
    Ok(())
}

#[test]
fn identical_work_ids_do_not_revoke_a_survey_or_reset_owner_review() -> TestResult {
    let mut book = created()?;
    change(&mut book, 1, evidence("h1", "work:1", true), 2)?;
    let decision = review("h1", HypothesisStatus::Rejected, "Owner review");
    change(&mut book, 2, decision, 3)?;
    offer(&mut book, 3, "work:1")?;
    let before = first(&book)?.clone();
    book.settle_topic_evidence(at(21)?, |_, _| Availability::Withdrawn);
    assert_eq!(first(&book)?.proposal, before.proposal);
    offer(&mut book, 5, "replacement")?;
    let view = assessment(&book)?;
    assert_eq!(view.reviewed_status, Some(HypothesisStatus::Rejected));
    assert_eq!(view.suggested_status, Some(HypothesisStatus::Supported));
    assert_eq!((view.supporting, view.opposing, view.withdrawn), (0, 0, 1));
    assert!(view.reopened && !view.conflicting_stances());
    assert_eq!(first(&book)?.decision, before.decision);
    assert_eq!(first(&book)?.history, before.history);
    let reopen = review("h1", HypothesisStatus::Open, "Recheck");
    change(&mut book, 6, reopen, 24)?;
    assert!(!first(&book)?.needs_review());
    Ok(())
}

fn measured(
    book: &mut Notebook,
    schedule: &str,
    run: &str,
    tick: i64,
    side: Stance,
) -> TestResult {
    let revision = topic(book)?.revision;
    let change_row = TopicChange::AddEvidence {
        hypothesis: Some(work("h1")),
        stance: Some(side),
        schedule: work(schedule),
        run: work(run),
        source: Some(ObservedSource {
            digest: ContentDigest::of(run.as_bytes()),
            url: "https://example.org/rail".into(),
            observed_at: at(tick)?,
        }),
    };
    change(book, revision, change_row, 10)?;
    Ok(())
}

#[test]
fn opposite_changes_survive_aggregation_and_loss_never_bridges_a_gap() -> TestResult {
    let mut book = created()?;
    measured(&mut book, "east", "last", 3, Stance::For)?;
    measured(&mut book, "west", "last", 3, Stance::Against)?;
    measured(&mut book, "east", "first", 1, Stance::For)?;
    measured(&mut book, "east", "middle", 2, Stance::Against)?;
    measured(&mut book, "west", "middle", 2, Stance::For)?;
    let prior = topic(&book)?.clone();
    let view = assessment(&book)?;
    assert_eq!((view.supporting, view.opposing), (3, 2));
    assert!(view.conflicting_stances() && view.opposing_changes());
    assert_eq!(view.changes.toward_support, 1);
    assert_eq!(view.changes.toward_opposition, 1);
    assert_eq!(topic(&book)?, &prior);
    book.settle_topic_evidence(at(11)?, |schedule, run| {
        if schedule.as_str() == "east" && run.as_str() == "middle" {
            Availability::Withdrawn
        } else {
            Availability::Available
        }
    });
    let view = assessment(&book)?;
    assert_eq!((view.supporting, view.opposing, view.withdrawn), (3, 1, 1));
    assert!(view.conflicting_stances() && !view.opposing_changes());
    assert_eq!(view.changes.toward_opposition, 1);
    assert_eq!((view.changes.unknown, view.changes.unchanged), (1, 0));
    assert!(!first(&book)?.needs_review());
    Ok(())
}

#[test]
fn ambiguous_pairs_abstain_and_duplicate_references_fail_closed() -> TestResult {
    let mut book = created()?;
    assert!(topic(&book)?.evidence_review(&work("missing")).is_none());
    assert_eq!(assessment(&book)?.changes, StanceChanges::default());
    measured(&mut book, "a", "first", 1, Stance::For)?;
    assert_eq!(assessment(&book)?.changes.unknown, 1);
    measured(&mut book, "a", "second", 2, Stance::For)?;
    assert_eq!(assessment(&book)?.changes.unchanged, 1);
    let mut changed = topic(&book)?.clone();
    let [first, second] = changed.evidence.as_mut_slice() else {
        return Err(TestError::Missing("pair"));
    };
    second.digest = first.digest;
    second.stance = Some(Stance::Against);
    let id = work("h1");
    let unknown = |topic: &ResearchTopic| {
        topic
            .evidence_review(&id)
            .is_some_and(|view| view.changes.unknown == 1)
    };
    assert!(unknown(&changed));
    let mut changed = topic(&book)?.clone();
    let last = changed.evidence.last_mut().ok_or(TestError::Missing("last"))?;
    last.url = Some("https://example.org/bus".into());
    assert!(unknown(&changed));
    measured(&mut book, "a", "tie", 1, Stance::Against)?;
    assert!(unknown(topic(&book)?));
    let mut changed = topic(&book)?.clone();
    let duplicate = changed
        .evidence
        .last()
        .ok_or(TestError::Missing("last"))?
        .clone();
    changed.evidence.push(duplicate);
    assert!(changed.evidence_review(&id).is_none());
    Ok(())
}

#[test]
fn contrary_attachment_reopens_once_and_never_overrules_a_review() -> TestResult {
    let mut book = created()?;
    let decided = review("h1", HypothesisStatus::Supported, "Initial review");
    change(&mut book, 1, decided, 2)?;
    measured(&mut book, "daily", "one", 3, Stance::For)?;
    let mut expected = first(&book)?.clone();
    assert!(!expected.needs_review());
    measured(&mut book, "daily", "two", 4, Stance::Against)?;
    expected.reopened = true;
    assert_eq!(first(&book)?, &expected);
    let confirmed = review("h1", HypothesisStatus::Supported, "Considered both");
    change(&mut book, 4, confirmed, 12)?;
    let mut replay = evidence("h1", "two", false);
    if let TopicChange::AddEvidence { schedule, stance, .. } = &mut replay {
        *schedule = work("daily");
        *stance = Some(Stance::Against);
    }
    assert!(change(&mut book, 3, replay, 13)?.replay);
    assert!(assessment(&book)?.conflicting_stances());
    assert!(!first(&book)?.needs_review());
    assert_eq!(topic(&book)?.revision, 5);
    Ok(())
}

#[test]
fn editing_a_pending_statement_clears_only_its_suggestion_and_context_mark() -> TestResult {
    let mut book = created()?;
    change(&mut book, 1, evidence("h1", "old", true), 2)?;
    offer(&mut book, 2, "survey")?;
    book.settle_topic_evidence(at(21)?, |_, _| Availability::Withdrawn);
    assert!(first(&book)?.reopened);
    let edited = save(&[("h1", "A revised statement"), ("h2", "It takes place")]);
    change(&mut book, 4, edited, 22)?;
    let row = first(&book)?;
    assert!(!row.needs_review() && !row.reviewed());
    assert_eq!(row.decision.status, HypothesisStatus::Open);
    assert_eq!(assessment(&book)?.withdrawn, 1);
    Ok(())
}

#[test]
fn survey_receipt_binds_origin_and_loss_cannot_replay_or_erase_a_replacement() -> TestResult {
    let mut book = created()?;
    let id = work(TOPIC);
    let first_pin = ContentDigest::of(b"first approved occurrence");
    let second_pin = ContentDigest::of(b"second approved occurrence");
    let update = suggestion(HypothesisStatus::Supported);
    let available = |_: &WorkId, _: &WorkId| Availability::Available;
    let lost = std::collections::BTreeSet::from([first_pin]);
    book.propose_survey_update(&id, 1, update.clone(), first_pin, at(2)?)
        .map_err(crate::test_support::ctx("accept"))?;
    assert!(matches!(
        book.propose_survey_update(&id, 1, update.clone(), second_pin, at(3)?),
        Err(TopicRefusal::Conflict { current: Some(2) })
    ));
    let mut replacement = book.clone();
    replacement
        .propose_update(&id, 2, update.clone(), at(3)?)
        .map_err(crate::test_support::ctx("replace with unbound proposal"))?;
    let before = topic(&replacement)?.clone();
    replacement.settle_topic_sources(at(4)?, available, &lost);
    assert_eq!(topic(&replacement)?, &before);
    assert!(!serde_json::to_string(&replacement)?.contains("\"surveys\""));

    let mut reviewed = book.clone();
    let decision = review("h1", HypothesisStatus::Rejected, "Checked by owner");
    change(&mut reviewed, 2, decision, 3)?;
    let before = topic(&reviewed)?.clone();
    reviewed.settle_topic_sources(at(4)?, available, &lost);
    assert_eq!(topic(&reviewed)?, &before);

    book.settle_topic_sources(at(4)?, available, &lost);
    assert!(first(&book)?.proposal.is_none());
    let after = topic(&book)?.clone();
    assert_eq!(after.revision, 3);
    let replay = book
        .propose_survey_update(&id, 1, update, first_pin, at(5)?)
        .map_err(crate::test_support::ctx("replay"))?;
    assert!(replay.replay && replay.current_revision == 3);
    book.settle_topic_sources(at(6)?, available, &lost);
    assert_eq!(topic(&book)?, &after);
    Ok(())
}
