use std::{fs::File, os::unix::fs::PermissionsExt as _};

use harw_protocol::dod::{TriageAnswer, incident::Uncertainty};
use tempfile::TempDir;

use super::*;
use crate::{
    personal_uia_defense::{
        reflection::{
            LessonKind,
            tests::{decision, record},
        },
        state::fixture,
        withdrawal,
    },
    personal_uia_provision::open_private,
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const ALLOW: TriageAnswer = TriageAnswer::AllowCurrent;
const GAP: Uncertainty = Uncertainty::SensorUnbound;
const LIMITATION: LessonKind = LessonKind::KnownGap { gap: GAP };

fn remote() -> TestResult<(TempDir, File)> {
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = open_private(root.path())?;
    Ok((root, directory))
}

fn locked(directory: &File, current: State) -> TestResult<Locked<'_>> {
    let principal = fixture::principal("assistant-a", "exec")?;
    let name = principal.slot()?;
    Ok(Locked::at(
        directory,
        principal,
        current,
        name,
        "exec".into(),
    ))
}

/// A stored assignment with only the duty to learn, two decisions and these
/// enabled fields.
fn learning(directory: &File, fields: &[Field]) -> TestResult<State> {
    let principal = fixture::principal("assistant-a", "exec")?;
    let end = now() + 600;
    let before = fixture::put(directory, &principal, None, end)?;
    let mut state = before.granted(&principal, &[Duty::Learn], end, now())?;
    let mut decisions = vec![decision(7, ALLOW), decision(2, ALLOW)];
    for row in &mut decisions {
        row.expires_unix = end;
    }
    state.edit(&principal)?.decisions = decisions;
    let binding = enrollment(state.current(&principal)?)?;
    for field in fields {
        state.preferences.fields.push(Policy {
            field: *field,
            enrollment: binding,
            expires_unix: end,
            pinned: false,
            rows: Vec::new(),
            lessons: Vec::new(),
        });
    }
    locked(directory, before)?.store(&state)?;
    Ok(state)
}

/// One incident with a limitation, a false alarm and one proposal.
fn incident() -> TestResult<IncidentRecord> {
    record(&[(60, &[GAP]), (70, &[GAP])])
}

fn derived(
    directory: &File,
    state: &State,
    record: &IncidentRecord,
    kind: LessonKind,
) -> TestResult<LearningCandidate> {
    let locked = locked(directory, state.clone())?;
    let a = locked.current.current(&locked.principal)?;
    let list = reflected(&locked, a, record)?;
    Ok(list
        .into_iter()
        .find(|row| row.kind == kind)
        .ok_or("candidate")?)
}

/// The kinds which an observed incident shows as open.
fn open(directory: &File, state: &State, record: &IncidentRecord) -> TestResult<Vec<String>> {
    let locked = locked(directory, state.clone())?;
    let a = locked.current.current(&locked.principal)?;
    let mut result = json!({});
    suggest(&mut result, &locked, a, record);
    Ok(result["learning"]["open"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["kind"].as_str().map(str::to_owned))
        .collect())
}

/// The state after this candidate was accepted.
fn accepting(
    directory: &File,
    state: &State,
    record: &IncidentRecord,
    kind: LessonKind,
) -> TestResult<State> {
    let candidate = derived(directory, state, record, kind)?;
    let mut next = state.revised()?;
    next.preferences
        .accept(candidate, Some("Eigene Worte"), next.revision, now())?;
    next.preferences.validate(&next)?;
    Ok(next)
}

fn held(state: &State) -> Vec<&Lesson> {
    state
        .preferences
        .fields
        .iter()
        .flat_map(|policy| &policy.lessons)
        .collect()
}

fn review(confirm: Option<String>) -> DodReview {
    DodReview { confirm }
}

#[test]
fn a_state_without_lessons_keeps_its_bytes() -> TestResult {
    let (_root, directory) = remote()?;
    let state = learning(&directory, &[Field::DecisionPattern])?;
    let old = serde_json::to_string(&state)?;
    for added in ["lessons", "declined", "rationale", "outcome"] {
        assert!(!old.contains(added), "{added}");
    }
    let read: State = serde_json::from_str(&old)?;
    assert!(read == state);
    assert_eq!(serde_json::to_string(&read)?, old);
    let empty: Preferences = serde_json::from_str(r#"{"fields":[],"removed":[]}"#)?;
    assert!(empty.is_empty());

    // An unknown outcome is visible, and a note is no part of the link.
    let mut noted = decision(7, ALLOW);
    assert_eq!(noted.view().get("outcome"), Some(&Value::Null));
    let link = source(&noted)?;
    noted.rationale = Some("Geplantes Update.".into());
    assert_eq!(source(&noted)?, link);
    Ok(())
}

#[test]
fn an_incident_suggests_only_for_enabled_fields() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let none = learning(&directory, &[Field::DecisionPattern])?;
    assert!(open(&directory, &none, &record)?.is_empty());

    let (_root, directory) = remote()?;
    let state = learning(&directory, &[Field::Limitation, Field::IncidentLesson])?;
    assert_eq!(
        open(&directory, &state, &record)?,
        ["known_gap", "false_alarm"]
    );
    // Neither an ended field nor another rule nor another duty suggests.
    let mut ended = state.clone();
    for policy in &mut ended.preferences.fields {
        policy.expires_unix = 1;
    }
    assert!(open(&directory, &ended, &record)?.is_empty());
    let mut foreign = record.clone();
    foreign.occurrences[0].rule = "egress-flow".into();
    assert!(open(&directory, &state, &foreign)?.is_empty());
    let mut revoked = state.clone();
    let principal = fixture::principal("assistant-a", "exec")?;
    revoked
        .edit(&principal)?
        .grant
        .as_mut()
        .ok_or("grant")?
        .learn = false;
    assert!(open(&directory, &revoked, &record)?.is_empty());

    // Decisions of several people are no input, the limitation remains.
    let mut several = state;
    several.edit(&principal)?.decisions[1].actor = Some(ContentDigest::of(b"another"));
    assert_eq!(open(&directory, &several, &record)?, ["known_gap"]);
    Ok(())
}

#[test]
fn an_answered_candidate_does_not_come_back() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let state = learning(&directory, &[Field::Limitation, Field::PolicyImprovement])?;
    let state = accepting(&directory, &state, &record, LIMITATION)?;
    assert_eq!(open(&directory, &state, &record)?, ["improve_coverage"]);
    let id = held(&state)[0].candidate.id.to_string();
    assert_eq!(held(&state)[0].wording.as_deref(), Some("Eigene Worte"));

    // An accepted entry is removed, not rejected.
    let limit = derived(&directory, &state, &record, LIMITATION)?;
    let mut next = state.revised()?;
    assert!(next.preferences.reject(&limit, now()).is_err());
    let proposal = derived(&directory, &state, &record, LessonKind::ImproveCoverage)?;
    next.preferences.reject(&proposal, now())?;
    next.preferences.validate(&next)?;
    assert!(open(&directory, &next, &record)?.is_empty());

    // The same entries change nothing, and an own wording stays.
    let same = next.preferences.clone();
    next.preferences.accept(limit, None, next.revision, now())?;
    assert!(next.preferences == same);
    // New sources need a new answer.
    let more = self::record(&[(60, &[GAP]), (70, &[GAP]), (80, &[GAP])])?;
    assert_eq!(open(&directory, &next, &more)?, ["known_gap"]);
    let update = derived(&directory, &next, &more, LIMITATION)?;
    next.preferences
        .accept(update, None, next.revision, now())?;
    assert_eq!(held(&next).len(), 1);
    assert_eq!(held(&next)[0].candidate.sources.len(), 3);
    assert_eq!(held(&next)[0].wording.as_deref(), Some("Eigene Worte"));

    next.preferences.reword(&id, None, next.revision, now())?;
    assert!(held(&next)[0].wording.is_none());
    let long = "a".repeat(241);
    assert!(
        next.preferences
            .reword(&id, Some(&long), next.revision, now())
            .is_err()
    );

    next.preferences.remove(&id)?;
    assert!(matches!(
        next.preferences.remove(&id),
        Err(HostError::NotFound)
    ));
    next.preferences.validate(&next)?;
    assert!(open(&directory, &next, &more)?.is_empty());
    // The refusal outlives the field, and only a new acceptance ends it.
    next.preferences.reset();
    assert!(!next.preferences.is_empty());
    assert_eq!(next.preferences.declined.len(), 2);
    Ok(())
}

#[test]
fn a_withdrawn_decision_takes_its_lesson_along() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let fields = [
        Field::DecisionPattern,
        Field::Limitation,
        Field::IncidentLesson,
    ];
    let state = learning(&directory, &fields)?;
    let state = accepting(&directory, &state, &record, LIMITATION)?;
    let state = accepting(&directory, &state, &record, LessonKind::FalseAlarm)?;
    let principal = fixture::principal("assistant-a", "exec")?;
    let older = state.current(&principal)?.decisions[1].clone();
    let left = |state: &State| -> Vec<LessonKind> {
        held(state).iter().map(|row| row.candidate.kind).collect()
    };
    assert_eq!(left(&state), [LIMITATION, LessonKind::FalseAlarm]);

    for forget in [false, true] {
        let mut next = state.revised()?;
        // The lesson alone would not be valid any more.
        if forget {
            next.edit(&principal)?.decisions.remove(1);
        } else {
            next.edit(&principal)?.decisions[1].usage = DodDecisionUse::Ignore;
        }
        assert!(next.preferences.validate(&next).is_err());
        next.preferences.withdraw(&older, forget)?;
        next.preferences.validate(&next)?;
        assert_eq!(left(&next), [LIMITATION]);
    }

    let mut next = state.revised()?;
    let change = Change::Record {
        field: Field::DecisionPattern,
        value: Choice::OneOff,
        receipt: older.receipt.request.request_id.clone(),
        replaces: None,
        review: review(None),
    };
    let view = next
        .preferences
        .record(next.revision, &older, &change, now())?;
    assert_eq!(view["removed_lessons"], 1);
    assert_eq!(left(&next), [LIMITATION]);
    assert!(open(&directory, &next, &record)?.is_empty());

    // Clearing the field also refuses its former lessons.
    let mut next = state.revised()?;
    let decisions = state.current(&principal)?.decisions.clone();
    next.preferences
        .clear(Field::IncidentLesson, &decisions, false)?;
    next.preferences.validate(&next)?;
    assert_eq!(left(&next), [LIMITATION]);
    assert!(open(&directory, &next, &record)?.is_empty());
    Ok(())
}

#[test]
fn a_pinned_field_changes_only_by_removal() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let state = learning(&directory, &[Field::Limitation])?;
    let mut state = accepting(&directory, &state, &record, LIMITATION)?;
    let limit = derived(&directory, &state, &record, LIMITATION)?;
    let id = limit.id.to_string();
    state.preferences.fields[0].pinned = true;
    let revision = state.revision;
    let preferences = &mut state.preferences;
    assert!(preferences.reword(&id, None, revision, now()).is_err());
    assert!(preferences.reject(&limit, now()).is_err());
    assert!(preferences.accept(limit, None, revision, now()).is_err());
    preferences.fields[0].expires_unix = 1;
    preferences.remove(&id)?;
    assert!(held(&state).is_empty());
    Ok(())
}

#[test]
fn a_changed_lesson_is_not_accepted_from_the_file() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let state = learning(&directory, &[Field::Limitation, Field::IncidentLesson])?;
    let state = accepting(&directory, &state, &record, LessonKind::FalseAlarm)?;
    let changes: [fn(&mut Lesson); 7] = [
        |lesson| lesson.candidate.id = ContentDigest::of(b"other"),
        |lesson| lesson.candidate.kind = LIMITATION,
        |lesson| lesson.candidate.sources.clear(),
        |lesson| lesson.candidate.sources[0].digest = ContentDigest::of(b"unknown"),
        |lesson| lesson.candidate.sources[0] = lesson.candidate.sources[1].clone(),
        |lesson| lesson.wording = Some("zwei\nZeilen".into()),
        |lesson| lesson.revision = u64::MAX,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut changed = state.clone();
        change(&mut changed.preferences.fields[1].lessons[0]);
        assert!(changed.preferences.validate(&changed).is_err(), "{index}");
    }
    let mut doubled = state;
    let id = ContentDigest::of(b"declined");
    doubled.preferences.declined = vec![id, id];
    assert!(doubled.preferences.validate(&doubled).is_err());
    Ok(())
}

#[test]
fn the_oldest_refusal_makes_room() {
    let mut preferences = Preferences::default();
    for index in 0..=MAX_DECLINED {
        preferences.decline(ContentDigest::of(&index.to_be_bytes()));
    }
    assert_eq!(preferences.declined.len(), MAX_DECLINED);
    let first = ContentDigest::of(&0_usize.to_be_bytes());
    assert!(!preferences.declined.contains(&first));
}

#[test]
fn a_chat_gets_only_kinds_and_counts() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let state = learning(&directory, &[Field::Limitation, Field::IncidentLesson])?;
    let state = accepting(&directory, &state, &record, LIMITATION)?;
    let mut state = accepting(&directory, &state, &record, LessonKind::FalseAlarm)?;
    let principal = fixture::principal("assistant-a", "exec")?;
    state.edit(&principal)?.decisions[0].rationale = Some("Geplantes Update.".into());
    let lesson = held(&state)[1].clone();
    let a = state.current(&principal)?;
    let view = state.preferences.reviewed(a, now()).ok_or("reviewed")?;
    assert_eq!(view[0]["field"], "limitation");
    assert_eq!(view[0]["lessons"][0]["gap"], "sensor_unbound");
    assert_eq!(view[1]["lessons"][0]["kind"], "false_alarm");
    assert_eq!(view[1]["lessons"][0]["support"], 2);
    let text = view.to_string();
    for hidden in [
        "Eigene Worte".to_owned(),
        "Geplantes Update".to_owned(),
        "presentation".to_owned(),
        lesson.candidate.kind.text().to_owned(),
        lesson.candidate.id.to_string(),
        lesson.candidate.sources[0].digest.to_string(),
        record.id.to_string(),
    ] {
        assert!(!text.contains(&hidden), "{hidden}");
    }

    // Without one attributable person the lessons remain, no choice does.
    state.edit(&principal)?.decisions[1].actor = Some(ContentDigest::of(b"another"));
    let a = state.current(&principal)?;
    let view = state.preferences.reviewed(a, now()).ok_or("several")?;
    assert_eq!(view[0]["confidence"], "not_attributable");
    assert_eq!(view.as_array().map(Vec::len), Some(3));

    // Beside a proposal only lessons of other incidents appear.
    let beside = |incident| super::super::projection::accepted(&state.preferences, incident, now());
    assert!(beside(Some(record.id)).is_none());
    let other = beside(Some(ContentDigest::of(b"another incident"))).ok_or("other")?;
    assert_eq!(other["lessons"].as_array().map(Vec::len), Some(2));
    assert_eq!(other["changes_proposal"], false);
    Ok(())
}

#[test]
fn a_preview_and_its_confirmation_name_the_same_state() -> TestResult {
    let (_root, directory) = remote()?;
    let record = incident()?;
    let state = learning(&directory, &[Field::Limitation])?;
    let locked = locked(&directory, state.clone())?;
    let step = |confirm: Option<String>| -> TestResult<Value> {
        let candidate = derived(&directory, &state, &record, LIMITATION)?;
        let mut next = state.revised()?;
        let view = next
            .preferences
            .accept(candidate, None, next.revision, now())?;
        fits(&locked, &next)?;
        Ok(publish(
            &locked,
            next,
            &review(confirm),
            "accept_lesson",
            view,
        )?)
    };
    let preview = step(None)?;
    assert_eq!(preview["state"], "preview");
    assert!(step(Some("other".into())).is_err());
    let token = preview["confirm"].as_str().ok_or("token")?.to_owned();
    assert_eq!(step(Some(token.clone()))?["state"], "committed");
    // Used up by the stored revision.
    assert!(step(Some(token)).is_err());
    Ok(())
}

#[test]
fn a_reason_is_cleared_without_a_readable_incident_store() -> TestResult {
    let (root, directory) = remote()?;
    let before = learning(&directory, &[Field::Limitation])?;
    let principal = fixture::principal("assistant-a", "exec")?;
    let outcome = reflection::DecisionOutcome {
        kind: reflection::OutcomeKind::TriageConcluded,
        action: None,
        incident: ContentDigest::of(b"incident"),
        receipt: ContentDigest::of(b"receipt"),
        at_unix: None,
    };
    let mut state = before.revised()?;
    let noted = &mut state.edit(&principal)?.decisions[0];
    noted.rationale = Some("Geplantes Update.".into());
    noted.outcome = Some(outcome.clone());
    let decision = noted.clone();
    locked(&directory, before)?.store(&state)?;

    let scope = &principal.assistant.key.scope;
    let owner = digest(&("harw.dod.incident-owner.v1", scope))?;
    let store = root.path().join(format!("dod-incidents-{owner}.json"));
    std::fs::write(&store, b"unreadable")?;
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600))?;

    let locked = locked(&directory, state)?;
    assert!(assessment::recorded(&locked).is_err());
    let other = Some("Anderer Grund.");
    assert!(annotate(&locked, &decision, other, false, &review(None)).is_err());

    let preview = annotate(&locked, &decision, None, true, &review(None))?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["details"]["rationale"], Value::Null);
    // The older outcome stays, the store takes nothing back.
    assert_eq!(preview["details"]["outcome"], json!(outcome));
    let token = preview["confirm"].as_str().ok_or("token")?.to_owned();
    let done = annotate(&locked, &decision, None, true, &review(Some(token)))?;
    assert_eq!(done["state"], "committed");
    Ok(())
}

#[test]
fn only_a_removal_counts_as_withdrawal() {
    use crate::cli::DodAssistantAction;

    let id = || "X".to_owned();
    let withdraws = |action: Change| withdrawal(&DodAssistantAction::Preferences { action });
    assert!(withdraws(Change::Remove {
        lesson: id(),
        review: review(None),
    }));
    for action in [
        Change::Review { incident: None },
        Change::Accept {
            incident: id(),
            candidate: id(),
            wording: None,
            review: review(None),
        },
        Change::Reject {
            incident: id(),
            candidate: id(),
            review: review(None),
        },
        Change::Reword {
            lesson: id(),
            wording: None,
            review: review(None),
        },
        Change::Annotate {
            receipt: id(),
            rationale: None,
            clear_rationale: true,
            review: review(None),
        },
    ] {
        assert!(!withdraws(action));
    }
}
