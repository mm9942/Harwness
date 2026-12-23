use super::*;
use harw_config::UiLanguage;
use harw_protocol::dod::{AssignedIncidentDetail, QuestionTicket};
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

fn detail(
    change: impl FnOnce(&mut serde_json::Value),
) -> serde_json::Result<AssignedIncidentDetail> {
    let digest = "ef".repeat(32);
    let mut value = serde_json::json!({
        "incident": {"instance": "00000000-0000-4000-8000-000000000002", "sequence": 10},
        "observed_unix": 150,
        "candidate": {
            "state": "stored",
            "operation": {"kind": "enforcement_proposal", "action": "freeze"},
            "consequence": "pauses_processes", "reversibility": "reversible",
            "approval": "signed_operator_action", "uncertainty": ["source_gap"],
            "created_unix": 100, "deadline_unix": 160, "progress": "open", "stale": true,
        },
        "evidence": {
            "supporting": [
                {"reference": {"source": "finding_record", "digest": digest,
                    "observed_unix": 90, "incomplete": false}, "stale": false},
                {"reference": {"source": "triage_verdict", "digest": digest,
                    "incomplete": true}, "stale": true},
            ],
            "answers_withheld": false,
        },
        "prior": {
            "state": "compared", "omitted": 2, "preferences": ["evidence_first"],
            "decisions": [{"answer": "treat_as_low", "decided_unix": 80, "pinned": true}],
        },
    });
    change(&mut value);
    serde_json::from_value(value)
}

#[test]
fn details_follow_the_question_control_and_an_older_host_changes_nothing() -> serde_json::Result<()>
{
    let detail = detail(|_| ())?;
    let plain = describe(&incident(), 0, 1, 150, true);
    assert_eq!(with_details(plain.clone(), None), plain);
    let lines = detail_lines(UiLanguage::English, Some(&detail));
    let body = with_details(plain.clone(), Some(lines));
    assert!(body.starts_with(&format!("{plain}\n\nAssessment for this incident\n")));
    assert_eq!(body.lines().filter(|line| *line == LOCATE).count(), 1);
    assert!(super::super::action_line_is_visible(
        &body,
        Rect::new(0, 0, 96, 20),
        &[LOCATE]
    ));
    assert!(!body.contains(&"ef".repeat(32)));
    assert!(!body.contains(|c: char| c.is_control() && c != '\n'));
    Ok(())
}

#[test]
fn every_part_of_the_assessment_has_its_own_line() -> serde_json::Result<()> {
    let detail = detail(|_| ())?;
    assert_eq!(
        detail_lines(UiLanguage::English, Some(&detail)),
        [
            "Assessment for this incident",
            "Recommendation: Consider the protective measure \"Pause processes\"",
            "Effect: Pause processes · can be undone",
            "Needs: a signed operator action",
            "Created 1970-01-01T00:01:40Z · Deadline 1970-01-01T00:02:40Z",
            "State: open",
            "Outdated: facts or deadline have changed.",
            "Uncertain: gap in the source",
            "Supporting evidence",
            "- Finding record · 1970-01-01T00:01:30Z",
            "- Triage result · time unknown · incomplete · outdated",
            "Contradicting evidence",
            "- none known",
            "No known gap in the current data",
            "Own work on this incident: unknown. The server did not send it.",
            "Past decisions in comparable cases",
            "- Treated as low · 1970-01-01T00:01:20Z · pinned",
            "- 2 more not shown",
            "Your reviewed preferences: evidence first",
            "Past decisions are only context. They do not preselect an answer.",
        ]
    );
    let german = detail_lines(UiLanguage::German, Some(&detail));
    assert_eq!(german[0], "Einschätzung zu diesem Vorfall");
    Ok(())
}

#[test]
fn unknown_withheld_and_empty_parts_stay_apart() -> serde_json::Result<()> {
    let lines = |detail: &AssignedIncidentDetail| detail_lines(UiLanguage::English, Some(detail));
    let has = |lines: &[String], text: &str| lines.iter().any(|line| line == text);
    assert_eq!(
        detail_lines(UiLanguage::English, None),
        ["No details released or confirmed for this incident."]
    );
    let withheld = lines(&detail(|value| {
        value["evidence"]["answers_withheld"] = true.into();
        value["coverage"] = serde_json::json!(["sensor_unbound", "target_unknown"]);
    })?);
    assert!(has(
        &withheld,
        "- Operator answers are not visible in this view."
    ));
    assert!(!has(&withheld, "- none known"));
    assert!(has(
        &withheld,
        "Current gaps: sensor not confirmed, target unknown"
    ));

    for (state, text) in [
        ("not_granted", "Recommendation: not released"),
        (
            "unreadable",
            "Recommendation: unknown, the incident record is not readable",
        ),
        ("none_stored", "Recommendation: none stored"),
    ] {
        let detail = detail(|value| value["candidate"] = serde_json::json!({"state": state}))?;
        assert!(has(&lines(&detail), text), "{state}");
    }
    for (state, text) in [
        ("not_granted", "Past decisions: not released"),
        (
            "not_comparable",
            "Past decisions: not comparable with the current evidence",
        ),
        ("compared", "Past decisions: no comparable case"),
    ] {
        let detail = detail(|value| value["prior"] = serde_json::json!({"state": state}))?;
        assert!(has(&lines(&detail), text), "{state}");
    }
    Ok(())
}
