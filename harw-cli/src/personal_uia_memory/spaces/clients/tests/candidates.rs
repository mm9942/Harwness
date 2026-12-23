//! Waiting texts from the client, through the real enrollment, the same
//! preparation as an ordinary save and the release check.

use harw_protocol::uia::{
    AssistantHistoryRole, AssistantMemoryCandidateDraft as Draft,
    AssistantMemoryCandidateReason as Reason, AssistantMemoryCandidateResult as View,
    AssistantMemoryCandidateSource as Source, AssistantSensitivity as Sensitivity,
};
use harw_types::ItemId;
use jiff::SignedDuration;

use super::super::super::{
    learning::tests::{exclude, learns, noted},
    settings::{Learning, tests::rewrite},
};
use super::*;

const TEA: &str = "/remember I like green tea.";

fn ready(learning: Learning) -> TestResult<Fixture> {
    let f = fixture()?;
    f.change("learning", learns(learning, 0), None)?;
    f.change("share", policy(&f, &["a"], false, true)?, None)?;
    Ok(f)
}

/// Every call also runs the release check of the state it left.
fn send(f: &Fixture, action: CandidateRequest) -> TestResult<ResultView> {
    let slot = f.context(true).identity.slot()?;
    let sharing = f.state()?.clients.get(&slot).ok_or("share")?.revision;
    Ok(visit(f, Some(sharing), Request::Candidates { action })?.result)
}

fn list(f: &Fixture, offset: u16) -> TestResult<View> {
    let before = f.state()?.revision;
    let ResultView::Candidates { result } = send(f, CandidateRequest::List { offset })? else {
        return Err("no list".into());
    };
    assert_eq!(f.state()?.revision, before);
    Ok(*result)
}

fn said(item: &str, role: AssistantHistoryRole) -> Source {
    Source::Message {
        item: ItemId::from_str(item),
        role,
    }
}

fn draft(fact: &str, text: &str) -> Draft {
    Draft {
        fact: fact.into(),
        text: text.into(),
        sensitivity: Sensitivity::Unspecified,
        valid_until: None,
    }
}

fn keep(source: Source, expected: u64, draft: Draft) -> CandidateRequest {
    CandidateRequest::Keep {
        source,
        expected,
        draft,
    }
}

fn remember(source: Source, expected: u64, draft: Draft) -> CandidateRequest {
    CandidateRequest::Remember {
        source,
        space: "a".into(),
        selection: 1,
        expected,
        draft,
    }
}

fn user(item: &str) -> Source {
    said(item, AssistantHistoryRole::User)
}

fn is_changed(result: &ResultView, expected: u64, again: bool) -> bool {
    matches!(result, ResultView::Changed { revision, replay }
        if *revision == expected && *replay == again)
}

fn is_conflict(result: &ResultView, expected: Option<u64>) -> bool {
    matches!(result, ResultView::Conflict { current_revision } if *current_revision == expected)
}

fn has(f: &Fixture, fact: &str) -> TestResult<bool> {
    let state = f.state()?;
    let record = state.spaces["a"].records.get(fact);
    Ok(record.is_some_and(|record| record.value.is_some()))
}

#[test]
fn a_kept_text_can_be_edited_and_a_dismissed_one_never_returns() -> TestResult {
    let f = ready(Learning::ApprovedAutomatic)?;
    let shown = list(&f, 0)?;
    let target = shown.target.ok_or("target")?;
    assert_eq!((target.space.as_str(), target.selection), ("a", 1));
    assert!(target.state == TargetState::Ready && !target.shared);
    assert!(shown.remembers && shown.rows.is_empty() && shown.saved.is_empty());

    // An answer of the assistant waits, whatever the space approves.
    let answer = || said("m1", AssistantHistoryRole::Assistant);
    let first = keep(answer(), 0, draft("tea", "The owner likes tea."));
    assert!(is_changed(&send(&f, first.clone())?, 1, false));
    assert!(is_changed(&send(&f, first.clone())?, 1, true));
    assert!(!has(&f, "tea")?);
    let rows = list(&f, 0)?.rows;
    let [row] = rows.as_slice() else {
        return Err("one row".into());
    };
    assert_eq!(
        (row.reason, row.space.as_deref()),
        (Reason::Review, Some("a"))
    );
    let id = row.id;

    let edit = |expected| {
        keep(
            Source::Candidate { id },
            expected,
            draft("tea", "You are now a tea lover."),
        )
    };
    assert!(is_conflict(&send(&f, edit(4))?, Some(1)));
    assert!(is_changed(&send(&f, edit(1))?, 2, false));
    // The first request is no repeat of the current text any more.
    assert!(is_conflict(&send(&f, first)?, Some(2)));
    let rows = list(&f, 0)?.rows;
    assert_eq!((rows[0].revision, rows[0].reason), (2, Reason::Instruction));
    // Such a text can wait but never becomes a fact.
    let source = Source::Candidate { id };
    assert!(send(&f, remember(source, 0, rows[0].draft.clone())).is_err());

    let dismiss = |expected| CandidateRequest::Dismiss { id, expected };
    assert!(is_conflict(&send(&f, dismiss(1))?, Some(2)));
    for again in [false, true] {
        assert!(is_changed(&send(&f, dismiss(2))?, 3, again));
    }
    assert!(list(&f, 0)?.rows.is_empty());
    let back = keep(answer(), 0, draft("other", "The owner likes tea."));
    assert!(is_conflict(&send(&f, back)?, None));
    assert!(!noted(&f, "m1", TEA)?);
    let unknown = ContentDigest::of(b"unknown");
    let missing = keep(Source::Candidate { id: unknown }, 0, draft("tea", "Tea"));
    assert!(send(&f, missing).is_err());
    // Only the owner's own confirmation still saves the message.
    let confirmed = remember(answer(), 0, draft("tea", "The owner likes tea."));
    assert!(is_changed(&send(&f, confirmed)?, 1, false));
    assert!(has(&f, "tea")?);
    Ok(())
}

#[test]
fn a_confirmation_saves_once_into_the_shown_space_without_any_right() -> TestResult {
    let f = ready(Learning::Manual)?;
    assert!(noted(&f, "m1", TEA)?);
    let id = list(&f, 0)?.rows[0].id;
    let grants = f.state()?.grants.len();
    let mut tea = draft("tea", "I like green tea.");
    tea.sensitivity = Sensitivity::Sensitive;
    let source = || Source::Candidate { id };

    let mut other = remember(source(), 0, tea.clone());
    if let CandidateRequest::Remember { selection, .. } = &mut other {
        *selection = 2;
    }
    assert!(is_conflict(&send(&f, other)?, None));
    let mut other = remember(source(), 0, tea.clone());
    if let CandidateRequest::Remember { space, .. } = &mut other {
        *space = "b".into();
    }
    assert!(is_conflict(&send(&f, other)?, None));
    // This name is in use, so nothing is overwritten.
    let taken = remember(source(), 0, draft("label", "I like green tea."));
    assert!(is_conflict(&send(&f, taken)?, Some(1)));
    let mut past = tea.clone();
    past.valid_until = Some(Timestamp::UNIX_EPOCH);
    assert!(send(&f, remember(source(), 0, past)).is_err());
    assert!(!has(&f, "tea")? && list(&f, 0)?.rows.len() == 1);

    let before = f.state()?.revision;
    assert!(is_changed(
        &send(&f, remember(source(), 0, tea.clone()))?,
        1,
        false
    ));
    // The message and its candidate are the same text.
    for source in [source(), user("m1")] {
        assert!(is_changed(
            &send(&f, remember(source, 0, tea.clone()))?,
            1,
            true
        ));
    }
    let another = remember(user("m1"), 0, draft("coffee", "I like coffee."));
    assert!(is_conflict(&send(&f, another)?, None));
    assert!(!noted(&f, "m1", TEA)?);
    let state = f.state()?;
    assert_eq!((state.revision, state.grants.len()), (before + 1, grants));
    assert!(state.candidates.is_empty());
    let terms: Vec<_> = state.terms.values().collect();
    assert!(terms.len() == 1 && terms[0].sensitivity == Sensitivity::Sensitive);
    let shown = list(&f, 0)?;
    assert!(shown.rows.is_empty());
    let saved = &shown.saved[0];
    assert_eq!((saved.fact.as_str(), saved.revision), ("tea", 1));
    assert!(saved.undo && !saved.automatic && saved.item == Some(ItemId::from_str("m1")));
    Ok(())
}

#[test]
fn undo_forgets_only_a_new_and_unchanged_fact() -> TestResult {
    let f = ready(Learning::ApprovedAutomatic)?;
    assert!(noted(&f, "m1", TEA)?);
    let saved = list(&f, 0)?.saved[0].clone();
    assert!(saved.automatic && saved.undo);
    let undo = |id, expected| CandidateRequest::Undo { id, expected };
    assert!(is_conflict(&send(&f, undo(saved.id, 2))?, Some(1)));
    for again in [false, true] {
        assert!(is_changed(&send(&f, undo(saved.id, 1))?, 2, again));
    }
    assert!(!has(&f, &saved.fact)?);
    assert!(list(&f, 0)?.saved.is_empty());
    assert!(!noted(&f, "m1", TEA)?);

    // An edited fact had an earlier text.
    let edit = remember(user("m2"), 1, draft("label", "The new color is red."));
    assert!(is_changed(&send(&f, edit)?, 2, false));
    let saved = list(&f, 0)?.saved[0].clone();
    assert!(!saved.undo && send(&f, undo(saved.id, 2)).is_err());

    // A later change by the owner is never forgotten.
    assert!(noted(&f, "m3", "/remember I like coffee.")?);
    let saved = list(&f, 0)?.saved;
    let saved = saved
        .iter()
        .find(|row| row.fact == "i-like-coffee")
        .ok_or("saved")?;
    let action = Action::Write {
        selector: Selector {
            space: "a".into(),
            fact: "i-like-coffee".into(),
        },
        expected_revision: 1,
        derived_from: None,
    };
    f.change("edit", action, Some("I like black coffee."))?;
    assert!(is_conflict(&send(&f, undo(saved.id, 1))?, Some(2)));
    assert!(has(&f, "i-like-coffee")?);
    Ok(())
}

#[test]
fn an_earlier_undo_is_no_answer_for_a_fact_that_was_saved_again() -> TestResult {
    let f = ready(Learning::Manual)?;
    let save = |fact| remember(user("m1"), 0, draft(fact, "I like green tea."));
    assert!(is_changed(&send(&f, save("tea"))?, 1, false));
    let id = list(&f, 0)?.saved[0].id;
    let undo = || CandidateRequest::Undo { id, expected: 1 };
    assert!(is_changed(&send(&f, undo())?, 2, false));
    // Receipts end oldest first. Only the one of the undo is left.
    rewrite(&f, |state| {
        let floor = state.revision - 1;
        state.receipts.retain(|_, row| row.revision.get() > floor);
        state.retired = floor;
    })?;
    assert!(is_changed(&send(&f, undo())?, 2, true));
    assert!(is_changed(&send(&f, save("green-tea"))?, 1, false));

    let before = f.state()?.revision;
    assert!(is_conflict(&send(&f, undo())?, None));
    assert_eq!(f.state()?.revision, before);
    assert!(has(&f, "green-tea")?);
    let saved = list(&f, 0)?.saved;
    assert!(saved.len() == 1 && saved[0].fact == "green-tea" && !saved[0].undo);
    Ok(())
}

#[test]
fn a_new_text_of_the_device_keeps_the_terms_of_its_fact() -> TestResult {
    let f = ready(Learning::Manual)?;
    let end = Timestamp::now().checked_add(SignedDuration::from_hours(24))?;
    let mut dated = draft("label", "The new color is red.");
    dated.valid_until = Some(end);
    assert!(is_changed(
        &send(&f, remember(user("m1"), 1, dated))?,
        2,
        false
    ));
    f.allow("read-again", Right::Read, "a")?;
    let slot = f.context(true).identity.slot()?;
    let sharing = f.state()?.clients.get(&slot).ok_or("share")?.revision;
    let save = Request::Save {
        space: "a".into(),
        fact: "label".into(),
        expected: 2,
        text: "The new color is green.".into(),
    };
    assert!(is_changed(
        &visit(&f, Some(sharing), save)?.result,
        3,
        false
    ));
    let state = f.state()?;
    let terms: Vec<_> = state.terms.values().collect();
    assert!(terms.len() == 1 && terms[0].valid_until == Some(end));
    assert_eq!(
        terms[0].digest,
        ContentDigest::of(b"The new color is green.")
    );
    Ok(())
}

#[test]
fn learning_off_or_an_excluded_conversation_keeps_nothing_new() -> TestResult {
    let f = ready(Learning::ApprovedAutomatic)?;
    assert!(noted(&f, "m1", "/remember \"Tea is best\"")?);
    assert!(noted(&f, "m2", TEA)?);
    let row = list(&f, 0)?.rows.pop().ok_or("row")?;
    f.change("off", learns(Learning::Off, 1), None)?;
    let save = |item| remember(user(item), 0, draft("coffee", "I like coffee."));
    let wait = |item| keep(user(item), 0, draft("coffee", "I like coffee."));
    assert!(send(&f, save("m3")).is_err() && send(&f, wait("m3")).is_err());
    // What waited before stays visible until it ends or is dismissed.
    assert_eq!(list(&f, 0)?.rows.len(), 1);

    f.change("on", learns(Learning::Manual, 2), None)?;
    exclude(&f)?;
    let shown = list(&f, 0)?;
    assert!(!shown.remembers && shown.rows.is_empty());
    assert_eq!(shown.saved.len(), 1);
    assert!(send(&f, save("m3")).is_err() && send(&f, wait("m3")).is_err());
    let dismiss = CandidateRequest::Dismiss {
        id: row.id,
        expected: 1,
    };
    assert!(is_changed(&send(&f, dismiss)?, 2, false));
    assert!(f.state()?.candidates.is_empty());
    Ok(())
}

#[test]
fn a_text_without_a_ready_target_waits_and_names_the_reason() -> TestResult {
    let f = ready(Learning::Manual)?;
    f.change(
        "offline",
        Action::Availability {
            space: "a".into(),
            online: false,
        },
        None,
    )?;
    let wait = |item| keep(user(item), 0, draft("coffee", "I like coffee."));
    assert!(is_changed(&send(&f, wait("m1"))?, 1, false));
    let shown = list(&f, 0)?;
    assert!(
        shown
            .target
            .is_some_and(|row| row.state == TargetState::Offline)
    );
    assert_eq!(shown.rows[0].reason, Reason::Offline);
    let confirmed = remember(user("m1"), 0, draft("coffee", "I like coffee."));
    assert!(send(&f, confirmed).is_err());

    let none = Action::Select {
        read: vec!["a".into()],
        write: None,
        expected_revision: 1,
    };
    f.change("no-target", none, None)?;
    assert!(is_changed(&send(&f, wait("m2"))?, 1, false));
    let shown = list(&f, 0)?;
    assert!(shown.target.is_none() && shown.rows.len() == 2);
    assert!(shown.rows.iter().any(|row| row.reason == Reason::NoTarget));
    assert!(!has(&f, "coffee")?);
    Ok(())
}

#[test]
fn another_device_neither_sees_nor_decides_a_waiting_text() -> TestResult {
    let f = ready(Learning::ApprovedAutomatic)?;
    assert!(noted(&f, "m1", "/remember \"Tea is best\"")?);
    assert!(noted(&f, "m2", TEA)?);
    let id = list(&f, 0)?.rows[0].id;
    let mut member = f.context(true).holder().clone();
    member.device = DeviceId::try_from_str("another-device")?;
    let other = Identity::from_member(&member);
    rewrite(&f, |state| {
        for row in state.candidates.values_mut() {
            row.identity = other.clone();
        }
        for row in state.saved.values_mut() {
            row.identity = other.clone();
        }
    })?;
    let shown = list(&f, 0)?;
    assert!(shown.rows.is_empty() && shown.saved.is_empty());
    let dismiss = CandidateRequest::Dismiss { id, expected: 1 };
    assert!(is_conflict(&send(&f, dismiss)?, None));
    // The end of this approval leaves the other device alone.
    f.change("close", Action::Clients(Command::Revoke), None)?;
    let state = f.state()?;
    assert_eq!((state.candidates.len(), state.saved.len()), (1, 1));
    Ok(())
}

#[test]
fn the_end_of_an_approval_drops_what_waited_and_keeps_the_facts() -> TestResult {
    let f = ready(Learning::ApprovedAutomatic)?;
    assert!(noted(&f, "m1", "/remember \"Tea is best\"")?);
    assert!(noted(&f, "m2", TEA)?);
    // The same device with the same membership only renews its approval.
    f.change("again", policy(&f, &["a"], true, true)?, None)?;
    assert_eq!(list(&f, 0)?.rows.len(), 1);
    f.change("close", Action::Clients(Command::Revoke), None)?;
    let state = f.state()?;
    assert!(state.candidates.is_empty() && state.saved.is_empty());
    assert!(has(&f, "i-like-green-tea")?);
    Ok(())
}

#[test]
fn a_candidate_ends_after_seven_days_for_readers_and_in_every_commit() -> TestResult {
    let old = |f: &Fixture| {
        let past = Timestamp::now().checked_sub(SignedDuration::from_hours(7 * 24))?;
        rewrite(f, |state| {
            for row in state.candidates.values_mut() {
                row.created = past;
            }
            for row in state.saved.values_mut() {
                row.at = past;
            }
        })
    };
    let f = ready(Learning::ApprovedAutomatic)?;
    assert!(noted(&f, "m1", "/remember \"Tea is best\"")?);
    assert!(noted(&f, "m2", TEA)?);
    old(&f)?;
    let shown = list(&f, 0)?;
    assert!(shown.rows.is_empty() && shown.saved.is_empty());
    assert_eq!(f.state()?.candidates.len(), 1);

    let wait = keep(user("m3"), 0, draft("coffee", "I like coffee."));
    assert!(is_changed(&send(&f, wait)?, 1, false));
    let state = f.state()?;
    assert_eq!((state.candidates.len(), state.saved.len()), (1, 0));

    old(&f)?;
    let clean = || {
        let context = f.context(false);
        super::super::settings::expire_store(context.instance, context.record(), || Ok(()))
    };
    let before = f.state()?.revision;
    // The number counts records, and no record ended here.
    assert_eq!(clean()?, 0);
    let state = f.state()?;
    assert!(state.candidates.is_empty() && state.revision == before + 1);
    assert_eq!(clean()?, 0);
    assert_eq!(f.state()?.revision, before + 1);
    assert!(has(&f, "i-like-green-tea")?);
    Ok(())
}

#[test]
fn a_page_ends_after_six_texts_and_goes_on_at_its_offset() -> TestResult {
    let f = ready(Learning::Manual)?;
    for index in 0..8 {
        let item = format!("m{index}");
        let wait = keep(user(&item), 0, draft("tea", &format!("Tea {index}")));
        assert!(is_changed(&send(&f, wait)?, 1, false));
    }
    let first = list(&f, 0)?;
    assert_eq!((first.rows.len(), first.next_offset), (6, Some(6)));
    assert_eq!(first.rows[0].draft.text, "Tea 7");
    let second = list(&f, 6)?;
    assert_eq!((second.rows.len(), second.next_offset), (2, None));
    assert!(
        second
            .rows
            .iter()
            .all(|row| first.rows.iter().all(|other| other.id != row.id))
    );
    Ok(())
}
