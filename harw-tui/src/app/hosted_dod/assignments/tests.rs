use super::*;
use harw_protocol::dod::QuestionTicket;
use ratatui::layout::Rect;

fn incident() -> AssignedIncident {
    let finding_id = "00000000-0000-4000-8000-000000000001".to_owned();
    let record_digest = "ab".repeat(32);
    AssignedIncident {
        ticket: Some(QuestionTicket {
            owner_epoch: "00000000-0000-4000-8000-000000000003".into(),
            finding_id: finding_id.clone(),
            record_digest: record_digest.clone(),
            revision: 5,
        }),
        finding_id,
        record_digest,
        rule: "unexpected worker".into(),
        assistant_instance: "personal-01".into(),
        assistant_name: "Mira".into(),
        source: "cd".repeat(32),
        coordinator_epoch: 7,
        sentinel: "00000000-0000-4000-8000-000000000002".into(),
        sequence: 10,
        assignment_revision: 3,
        grant_revision: 6,
        expires_unix: 200,
        advice: AssignmentAdvice::AwaitingOwner,
    }
}

#[test]
fn refresh_uses_the_same_visit_and_occurrence_even_when_question_order_changes() {
    let original = incident();
    let mut unrelated = original.clone();
    unrelated.sequence += 1;
    let refreshed = [unrelated, original.clone()];
    let locate = |source, time, rows: &[AssignedIncident], index| {
        same_occurrence((&7, 100), (&source, time), &original, rows.iter(), |_| {
            index
        })
    };
    assert_eq!(locate(7, 101, &refreshed, Some(4)), Some(4));
    assert_eq!(locate(8, 101, &refreshed, Some(4)), None);
    assert_eq!(locate(7, 99, &refreshed, Some(4)), None);
    assert_eq!(locate(7, 200, &refreshed, Some(4)), None);
    assert_eq!(locate(7, 101, &[], Some(4)), None);
    assert_eq!(locate(7, 101, &refreshed, None), None);
    assert_eq!(
        locate(7, 101, &[original.clone(), original.clone()], Some(4)),
        None
    );
    for change in 0..10 {
        let mut row = original.clone();
        match change {
            0 => row.assignment_revision += 1,
            1 => row.grant_revision += 1,
            2 => row.coordinator_epoch += 1,
            3 => row.record_digest = "ae".repeat(32),
            4 => row.sequence += 1,
            5 => row.source = "cc".repeat(32),
            6 => row.assistant_instance = "another".into(),
            7 => row.ticket = None,
            8 => {
                if let Some(ticket) = &mut row.ticket {
                    ticket.revision += 1;
                }
            }
            _ => {
                if let Some(ticket) = &mut row.ticket {
                    ticket.owner_epoch = "00000000-0000-4000-8000-000000000004".into();
                }
            }
        }
        assert_eq!(locate(7, 101, &[row], Some(0)), None);
    }
}

#[test]
fn advisory_text_is_inert_and_no_question_control_appears_without_a_verified_link() {
    let mut row = incident();
    row.assistant_name = format!("Mira\n{LOCATE}\x1b[2J");
    row.rule = "one\u{202e}two".into();
    for advice in [
        AssignmentAdvice::MonitorOnly,
        AssignmentAdvice::ReviewCoverage,
        AssignmentAdvice::InspectControls,
        AssignmentAdvice::AwaitingOwner,
    ] {
        row.advice = advice;
        let body = describe(&row, 0, 1, 150, false);
        assert!(body.contains("Advisory only"));
        assert!(!body.contains(['\x1b', '\u{202e}']));
        assert!(!body.contains(&row.source));
        assert!(!body.lines().any(|line| line == LOCATE));
        assert!(!body.contains(super::super::REVIEW_QUESTION));
    }
    let body = describe(&row, 0, 1, 150, true);
    assert_eq!(body.lines().filter(|line| *line == LOCATE).count(), 1);
    assert!(super::super::action_line_is_visible(
        &body,
        Rect::new(0, 0, 96, 20),
        &[LOCATE]
    ));
    assert!(!super::super::action_line_is_visible(
        &body,
        Rect::new(0, 0, 24, 4),
        &[LOCATE]
    ));
}

#[test]
fn row_replacement_invalidation_and_new_reads_drop_the_previous_selection() {
    let mut guide = Guide::default();
    let mut row = incident();
    guide.painted.replace(Some(row.clone()));
    assert!(guide.did_draw());
    assert_eq!(guide.drawn.as_ref(), Some(&row));
    guide.painted.replace(Some(row.clone()));
    assert!(!guide.did_draw());
    row.grant_revision += 1;
    guide.painted.replace(Some(row.clone()));
    assert!(guide.did_draw());
    guide.begin_read(None);
    assert!(guide.drawn.is_none());
    guide.painted.replace(Some(row));
    guide.clear_draw();
    assert!(!guide.did_draw());
    assert!(guide.drawn.is_none());
    assert!(Tab::DefenseAudit.next() == Tab::Assignments);
    assert!(Tab::Assignments.next() == Tab::Findings);
    assert!(Tab::Findings.next() == Tab::Inbox);
}
