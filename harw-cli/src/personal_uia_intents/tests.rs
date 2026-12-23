//! The sealed file and the step from a noted to a shown proposal.

use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

use harw_protocol::uia::{AssistantIntentTargetKind, AssistantIntentWish};
use jiff::SignedDuration;

use super::{
    promote::settle,
    storage::{FILE, Journal, MAX_MARKS, MAX_OPEN, MAX_ROWS, Mark, Phase, read},
    *,
};
use crate::{
    personal_uia_policy::tests::{TestResult, instance},
    personal_uia_provision::{STORE, open_private},
};

struct Fixture {
    _root: tempfile::TempDir,
    path: PathBuf,
    directory: File,
    record: PersonalUiaRecord,
    now: Timestamp,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let (root, remote, record) = instance()?;
        let path = remote.join(STORE);
        Ok(Self {
            directory: open_private(&path)?,
            path,
            _root: root,
            record,
            now: Timestamp::now(),
        })
    }

    fn key(&self) -> &AssistantInstanceKey {
        &self.record.instance
    }

    fn origin<'a>(&'a self, message: &'a ItemId, text: &str) -> Origin<'a> {
        Origin {
            directory: &self.directory,
            key: self.key(),
            thread: None,
            message,
            digest: ContentDigest::of(text.as_bytes()),
        }
    }

    fn row(&self, body: AssistantIntentBody, now: Timestamp) -> TestResult<Row> {
        let message = ItemId::new();
        let digest = ContentDigest::of(b"message");
        Ok(Row::new(
            self.key(),
            &message,
            digest,
            draft(body),
            None,
            now,
        )?)
    }

    fn journal(&self) -> TestResult<Journal> {
        Ok(read(&self.directory, self.key())?)
    }

    fn save(&self, journal: &Journal) -> Result<(), HostError> {
        Writer::begin(&self.directory, self.key())?.save(journal, || true)
    }
}

fn draft(body: AssistantIntentBody) -> Draft {
    Draft {
        body,
        question: None,
        candidates: Vec::new(),
    }
}

fn note_of(text: &str) -> AssistantIntentBody {
    AssistantIntentBody::Note {
        text: text.to_owned(),
    }
}

/// Adds a row and gives it the phase in which it is shown.
fn shown(journal: &mut Journal, mut row: Row, phase: Phase) -> TestResult {
    assert_eq!(journal.add(row.clone()), Added::New);
    row.head = Some(ItemId::new());
    row.phase = phase;
    Ok(journal.put(row)?)
}

#[test]
fn a_missing_file_is_empty_and_a_damaged_one_an_error() -> TestResult {
    let fixture = Fixture::new()?;
    assert!(fixture.journal()? == Journal::default());
    assert!(!fixture.path.join(FILE).exists());
    let mut journal = Journal::default();
    let row = fixture.row(note_of("Tomaten"), fixture.now)?;
    shown(&mut journal, row, Phase::Pending)?;
    fixture.save(&journal)?;
    assert!(fixture.journal()? == journal);
    let bytes = fs::read(fixture.path.join(FILE))?;
    assert!(!bytes.windows(7).any(|part| part == b"Tomaten"));

    // The file of one assistant is not the list of another one.
    let mut other = fixture.key().clone();
    other.scope.user_id = "u_20000000000000000000000000000000".into();
    assert!(read(&fixture.directory, &other).is_err());
    fs::write(fixture.path.join(FILE), &bytes[..bytes.len() / 2])?;
    fs::set_permissions(fixture.path.join(FILE), fs::Permissions::from_mode(0o600))?;
    assert!(fixture.journal().is_err());
    let message = ItemId::new();
    assert!(has_noted(&fixture.directory, fixture.key(), None, &message).is_err());
    let noted = note(
        &fixture.origin(&message, "note it"),
        draft(note_of("Tomaten")),
        "note it",
        || true,
    );
    assert_eq!(noted, Noted::Refused);
    Ok(())
}

#[test]
fn the_largest_journal_fits_and_no_open_row_is_dropped() -> TestResult {
    let fixture = Fixture::new()?;
    // Each of these bytes needs two in the stored form.
    let long = |number: usize| note_of(&format!("{number:04}{}", "\"".repeat(4092)));
    let mut journal = Journal::default();
    for number in 0..MAX_ROWS - MAX_OPEN {
        let row = fixture.row(long(number), fixture.now)?;
        shown(&mut journal, row, Phase::Dismissed)?;
    }
    for number in 0..MAX_OPEN {
        let row = fixture.row(long(number), fixture.now)?;
        shown(&mut journal, row, Phase::Pending)?;
    }
    for number in 0..MAX_MARKS + 1 {
        journal.mark(Mark {
            id: ContentDigest::of(&number.to_le_bytes()),
            content: ContentDigest::of(b"content"),
            row: journal.rows[0].id.clone(),
        });
    }
    fixture.save(&journal)?;
    assert!(fixture.journal()? == journal);
    assert!(
        journal
            .committed(ContentDigest::of(&0_usize.to_le_bytes()))
            .is_none()
    );

    let surplus = fixture.row(note_of("one more"), fixture.now)?;
    let before = journal.clone();
    assert_eq!(journal.add(surplus.clone()), Added::Full);
    assert!(journal == before);
    // With room for an open row, only the oldest settled one makes place.
    let (first, second) = (journal.rows[0].id.clone(), journal.rows[1].id.clone());
    let mut open = journal.rows[MAX_ROWS - 1].clone();
    open.phase = Phase::Retracted;
    journal.put(open)?;
    assert_eq!(journal.add(surplus), Added::New);
    assert_eq!(journal.rows.len(), MAX_ROWS);
    assert!(journal.row(&first).is_none() && journal.row(&second).is_some());
    // The marks of the dropped row are gone too.
    fixture.save(&journal)?;
    Ok(())
}

#[test]
fn an_open_proposal_disappears_quietly_after_thirty_days() -> TestResult {
    let fixture = Fixture::new()?;
    let mut journal = Journal::default();
    let row = fixture.row(note_of("Tomaten"), fixture.now)?;
    shown(&mut journal, row, Phase::Pending)?;
    let at = |days: i64| {
        fixture
            .now
            .checked_add(SignedDuration::from_hours(days * 24))
    };
    journal.tidy(at(29)?);
    assert_eq!((journal.rows.len(), journal.revision), (1, 1));
    journal.tidy(at(30)?);
    // The change of the list is visible, and nothing else remains.
    assert_eq!((journal.rows.len(), journal.revision), (0, 2));
    Ok(())
}

#[test]
fn a_noted_proposal_stays_hidden_until_the_reply() -> TestResult {
    let fixture = Fixture::new()?;
    let text = "Could you put\ntomatoes on my list";
    let (message, reply) = (ItemId::new(), ItemId::new());
    let origin = fixture.origin(&message, text);
    let evidence = "put tomatoes on my list";
    let refused = note(&origin, draft(note_of("tomatoes")), evidence, || false);
    assert_eq!(refused, Noted::Unknown);
    assert!(!has_noted(
        &fixture.directory,
        fixture.key(),
        None,
        &message
    )?);
    for _ in 0..2 {
        // The same proposal is there only once.
        let noted = note(&origin, draft(note_of("tomatoes")), evidence, || true);
        assert_eq!(noted, Noted::Stored);
    }
    let journal = fixture.journal()?;
    assert_eq!((journal.rows.len(), journal.revision), (1, 0));
    assert!(journal.rows[0].shown(fixture.now, None).is_none());
    assert!(has_noted(
        &fixture.directory,
        fixture.key(),
        None,
        &message
    )?);

    let committed = Reply {
        message: &message,
        reply: &reply,
        text,
        thread: None,
        about: None,
    };
    let key = fixture.key();
    promote(&fixture.directory, key, &committed, None, true, || true)?;
    let journal = fixture.journal()?;
    assert_eq!(journal.revision, 1);
    let row = &journal.rows[0];
    assert!(row.phase == Phase::Pending && row.revision == 1);
    assert!(row.head.as_ref() == Some(&reply) && row.evidence.is_none());
    // A second run finds nothing to do.
    promote(&fixture.directory, key, &committed, None, true, || true)?;
    assert!(fixture.journal()? == journal);
    Ok(())
}

#[test]
fn only_the_owners_own_words_can_show_a_noted_proposal() -> TestResult {
    let fixture = Fixture::new()?;
    let evidence = "put tomatoes on my list";
    let own = "please put tomatoes on my list";
    for (noted_for, text, enabled, expected) in [
        (own, own, true, 1),
        // The class was withdrawn meanwhile.
        (own, own, false, 0),
        // Another text than the one of the tool.
        ("something else", own, true, 0),
        (
            "> put tomatoes on my list",
            "> put tomatoes on my list",
            true,
            0,
        ),
        (
            "She said \"put tomatoes on my list\"",
            "She said \"put tomatoes on my list\"",
            true,
            0,
        ),
        // Two parts of the owner around a quotation are no sentence.
        (
            "put tomatoes \"never\" on my list",
            "put tomatoes \"never\" on my list",
            true,
            0,
        ),
    ] {
        let (message, reply) = (ItemId::new(), ItemId::new());
        let mut journal = Journal::default();
        let row = Row::new(
            fixture.key(),
            &message,
            ContentDigest::of(noted_for.as_bytes()),
            draft(note_of("tomatoes")),
            Some(evidence.to_owned()),
            fixture.now,
        )?;
        assert_eq!(journal.add(row), Added::New);
        let committed = Reply {
            message: &message,
            reply: &reply,
            text,
            thread: None,
            about: None,
        };
        settle(
            &mut journal,
            fixture.key(),
            &committed,
            None,
            enabled,
            fixture.now,
        )?;
        // A noted row that is not shown is gone.
        assert_eq!(journal.rows.len(), expected, "{text}");
    }
    Ok(())
}

#[test]
fn a_fixed_phrase_wins_and_an_answer_ends_the_older_question() -> TestResult {
    let fixture = Fixture::new()?;
    let remind = |due_at| AssistantIntentBody::Remind {
        text: "call".into(),
        due_at,
        time_zone: "UTC".into(),
        repeat: None,
    };
    let mut journal = Journal::default();
    let mut asked = fixture.row(remind(None), fixture.now)?;
    asked.question = Some(AssistantIntentQuestion::Time);
    shown(&mut journal, asked, Phase::NeedsAnswer)?;
    let question = journal.rows[0].id.clone();

    let (message, reply) = (ItemId::new(), ItemId::new());
    let text = "Remind me tomorrow at 9:00 to call";
    let later = fixture.now.checked_add(SignedDuration::from_hours(24))?;
    let guessed = later.checked_add(SignedDuration::from_hours(1))?;
    let row = Row::new(
        fixture.key(),
        &message,
        ContentDigest::of(text.as_bytes()),
        draft(remind(Some(guessed))),
        Some("Remind me".into()),
        fixture.now,
    )?;
    assert_eq!(journal.add(row), Added::New);
    let committed = Reply {
        message: &message,
        reply: &reply,
        text,
        thread: None,
        about: None,
    };
    // The class does not matter for what the host reads itself.
    let local = Some(draft(remind(Some(later))));
    settle(
        &mut journal,
        fixture.key(),
        &committed,
        local,
        false,
        fixture.now,
    )?;
    assert_eq!(journal.rows.len(), 2);
    let old = journal.row(&question).ok_or("no question")?;
    assert!(old.phase == Phase::Dismissed && old.question.is_none());
    let new = &journal.rows[1];
    assert!(new.phase == Phase::Pending && new.body == remind(Some(later)));
    fixture.save(&journal)?;
    Ok(())
}

#[test]
fn ending_a_schedule_and_ending_work_do_not_replace_each_other() -> TestResult {
    use AssistantIntentTargetKind::{Schedule, Work};
    let fixture = Fixture::new()?;
    let target = |kind, id: &str| AssistantIntentTarget {
        kind,
        id: id.to_owned(),
        revision: Some(1),
        label: "Garden".into(),
    };
    let asked = |kind, question| Draft {
        body: AssistantIntentBody::Cancel { target: None },
        question: Some(question),
        candidates: vec![target(kind, "one"), target(kind, "two")],
    };
    let work = || asked(Work, AssistantIntentQuestion::Target);
    let schedule = || asked(Schedule, AssistantIntentQuestion::Schedule);
    let named = |kind| {
        draft(AssistantIntentBody::Cancel {
            target: Some(target(kind, "one")),
        })
    };
    let text = "Stop the reminder and cancel the job";
    let run = |journal: &mut Journal, noted: Option<Draft>, local: Draft| -> TestResult {
        let (message, reply) = (ItemId::new(), ItemId::new());
        if let Some(noted) = noted {
            let row = Row::new(
                fixture.key(),
                &message,
                ContentDigest::of(text.as_bytes()),
                noted,
                Some("cancel the job".into()),
                fixture.now,
            )?;
            assert_eq!(journal.add(row), Added::New);
        }
        let committed = Reply {
            message: &message,
            reply: &reply,
            text,
            thread: None,
            about: None,
        };
        let key = fixture.key();
        Ok(settle(
            journal,
            key,
            &committed,
            Some(local),
            true,
            fixture.now,
        )?)
    };
    let mut journal = Journal::default();
    // Both questions of one message are shown.
    run(&mut journal, Some(work()), schedule())?;
    let phases = |journal: &Journal| -> Vec<_> {
        journal
            .rows
            .iter()
            .map(|row| (row.phase, row.question))
            .collect()
    };
    assert_eq!(
        phases(&journal),
        [
            (Phase::NeedsAnswer, Some(AssistantIntentQuestion::Schedule)),
            (Phase::NeedsAnswer, Some(AssistantIntentQuestion::Target)),
        ]
    );
    // An answer ends only the question about the same kind.
    run(&mut journal, None, named(Schedule))?;
    assert_eq!(
        phases(&journal),
        [
            (Phase::Dismissed, None),
            (Phase::NeedsAnswer, Some(AssistantIntentQuestion::Target)),
            (Phase::Pending, None),
        ]
    );
    run(&mut journal, None, named(Work))?;
    assert_eq!(phases(&journal)[1], (Phase::Dismissed, None));
    fixture.save(&journal)?;

    // For the same kind the fixed phrase still wins.
    let mut journal = Journal::default();
    run(&mut journal, Some(schedule()), named(Schedule))?;
    assert_eq!(phases(&journal), [(Phase::Pending, None)]);
    Ok(())
}

#[test]
fn a_question_without_an_answer_cannot_be_confirmed() -> TestResult {
    let fixture = Fixture::new()?;
    let target = |id: &str| AssistantIntentTarget {
        kind: AssistantIntentTargetKind::Schedule,
        id: id.to_owned(),
        revision: Some(1),
        label: "Garden".into(),
    };
    let mut row = fixture.row(AssistantIntentBody::Cancel { target: None }, fixture.now)?;
    row.question = Some(AssistantIntentQuestion::Schedule);
    row.candidates = vec![target("one"), target("two")];
    let mut journal = Journal::default();
    shown(&mut journal, row.clone(), Phase::NeedsAnswer)?;
    fixture.save(&journal)?;
    let mut wrong = Journal::default();
    row.question = None;
    row.candidates.clear();
    shown(&mut wrong, row, Phase::Pending)?;
    assert!(fixture.save(&wrong).is_err());
    assert!(fixture.journal()? == journal);
    Ok(())
}

#[test]
fn too_many_proposals_of_one_message_are_refused() -> TestResult {
    let fixture = Fixture::new()?;
    let message = ItemId::new();
    let origin = fixture.origin(&message, "note it");
    let wish = |number: usize| AssistantIntentBody::LearningWish {
        wish: AssistantIntentWish::Remember {
            text: format!("statement {number}"),
            scope: None,
            context: None,
        },
    };
    for number in 0..storage::MAX_PER_MESSAGE {
        let noted = note(&origin, draft(wish(number)), "note it", || true);
        assert_eq!(noted, Noted::Stored);
    }
    assert_eq!(
        note(&origin, draft(wish(99)), "note it", || true),
        Noted::Full
    );
    // The evidence must be long enough to be found again.
    assert_eq!(
        note(&origin, draft(wish(98)), "it", || true),
        Noted::Refused
    );
    Ok(())
}

fn thread(name: &str) -> TestResult<AssistantThreadId> {
    Ok(AssistantThreadId::parse(name).map_err(|_| "thread")?)
}

#[test]
fn two_conversations_with_the_same_message_id_do_not_meet() -> TestResult {
    let fixture = Fixture::new()?;
    let (thread, message) = (thread("holiday")?, ItemId::new());
    let text = "Could you put tomatoes on my list";
    let evidence = "put tomatoes on my list";
    let main = fixture.origin(&message, text);
    let named = Origin {
        thread: Some(&thread),
        ..fixture.origin(&message, text)
    };
    let noted = |thread| has_noted(&fixture.directory, fixture.key(), thread, &message);
    let stored = note(&main, draft(note_of("tomatoes")), evidence, || true);
    assert_eq!(stored, Noted::Stored);
    assert!(noted(None)? && !noted(Some(&thread))?);
    let stored = note(&named, draft(note_of("tomatoes")), evidence, || true);
    assert_eq!(stored, Noted::Stored);
    let mut journal = fixture.journal()?;
    assert_eq!(journal.rows.len(), 2);
    let (first, second) = (journal.rows[0].id.clone(), journal.rows[1].id.clone());
    assert_ne!(first, second);
    assert_eq!(journal.rows[1].thread.as_ref(), Some(&thread));

    // An open question in the main conversation about the same kind.
    let mut asked = fixture.row(note_of("which one"), fixture.now)?;
    asked.question = Some(AssistantIntentQuestion::Target);
    let question = asked.id.clone();
    shown(&mut journal, asked, Phase::NeedsAnswer)?;

    let reply = ItemId::new();
    let settled = |thread| Reply {
        message: &message,
        reply: &reply,
        text,
        thread,
        about: None,
    };
    let (key, now) = (fixture.key(), fixture.now);
    settle(&mut journal, key, &settled(Some(&thread)), None, true, now)?;
    let phase = |journal: &Journal, id: &str| journal.row(id).map(|row| row.phase);
    assert_eq!(phase(&journal, &second), Some(Phase::Pending));
    assert_eq!(phase(&journal, &first), Some(Phase::Staged));
    assert_eq!(phase(&journal, &question), Some(Phase::NeedsAnswer));
    let row = journal
        .row(&second)
        .and_then(|row| row.shown(now, None))
        .ok_or("not shown")?;
    assert_eq!(row.source.thread.as_ref(), Some(&thread));

    settle(&mut journal, key, &settled(None), None, true, now)?;
    assert_eq!(phase(&journal, &first), Some(Phase::Pending));
    assert_eq!(phase(&journal, &second), Some(Phase::Pending));
    assert_eq!(phase(&journal, &question), Some(Phase::Dismissed));
    fixture.save(&journal)?;
    Ok(())
}

#[test]
fn a_row_of_the_main_conversation_keeps_its_id_and_its_bytes() -> TestResult {
    let fixture = Fixture::new()?;
    let row = fixture.row(note_of("tomatoes"), fixture.now)?;
    let named = serde_json::to_vec(&(
        "harw.personal-uia.intent/v1",
        fixture.key(),
        &row.message,
        &row.body,
        row.question,
    ))?;
    assert_eq!(row.id, ContentDigest::of(&named).to_string());
    let same = row.clone().within(fixture.key(), None, None)?;
    assert!(same == row);
    let stored = serde_json::to_value(&same)?;
    assert!(stored.get("thread").is_none() && stored.get("about").is_none());

    let thread = thread("holiday")?;
    let named = row.clone().within(fixture.key(), Some(&thread), None)?;
    assert_ne!(named.id, row.id);
    assert_eq!(serde_json::to_value(&named)?["thread"], "holiday");
    Ok(())
}

#[test]
fn an_isolated_project_gets_no_proposal() -> TestResult {
    let fixture = Fixture::new()?;
    let project = thread(&format!("project-{}", "b2".repeat(32)))?;
    assert!(project.project_part().is_some());
    let row = fixture.row(note_of("tomatoes"), fixture.now)?;
    assert!(
        row.clone()
            .within(fixture.key(), Some(&project), None)
            .is_err()
    );
    let message = ItemId::new();
    let origin = Origin {
        thread: Some(&project),
        ..fixture.origin(&message, "note it")
    };
    let noted = note(&origin, draft(note_of("tomatoes")), "note it", || true);
    assert_eq!(noted, Noted::Refused);
    // A stored one makes the file invalid.
    let mut journal = Journal::default();
    let foreign = Row {
        thread: Some(project),
        ..row
    };
    shown(&mut journal, foreign, Phase::Pending)?;
    assert!(fixture.save(&journal).is_err());
    Ok(())
}

#[test]
fn only_the_wish_not_to_generalize_names_another_message() -> TestResult {
    let fixture = Fixture::new()?;
    let wish = || AssistantIntentBody::LearningWish {
        wish: AssistantIntentWish::DoNotGeneralize {},
    };
    let before = ItemId::new();
    for (body, about, valid) in [
        (wish(), Some(&before), true),
        // It stays readable, although nobody can confirm it.
        (wish(), None, true),
        (note_of("tomatoes"), Some(&before), false),
    ] {
        let row = fixture
            .row(body, fixture.now)?
            .within(fixture.key(), None, about)?;
        let mut journal = Journal::default();
        shown(&mut journal, row, Phase::Pending)?;
        assert_eq!(fixture.save(&journal).is_ok(), valid);
    }

    let (message, reply) = (ItemId::new(), ItemId::new());
    for (body, about, rows) in [
        (wish(), None, 0),
        (wish(), Some(&before), 1),
        (note_of("tomatoes"), Some(&before), 1),
    ] {
        let named = body == wish();
        let mut journal = Journal::default();
        let committed = Reply {
            message: &message,
            reply: &reply,
            text: "Don't generalize that",
            thread: None,
            about,
        };
        let (key, now) = (fixture.key(), fixture.now);
        settle(&mut journal, key, &committed, Some(draft(body)), true, now)?;
        assert_eq!(journal.rows.len(), rows);
        if let Some(row) = journal.rows.first() {
            assert_eq!(row.about.as_ref(), about.filter(|_| named));
        }
    }
    Ok(())
}
