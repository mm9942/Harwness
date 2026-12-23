use super::*;

const OWNER: &str = "00000000-0000-4000-8000-000000000001";
const FINDING: &str = "00000000-0000-4000-8000-000000000002";
const SENTINEL: &str = "00000000-0000-4000-8000-000000000003";

fn example() -> Snapshot {
    let mut snapshot = empty();
    let ticket = QuestionTicket {
        owner_epoch: OWNER.into(),
        finding_id: FINDING.into(),
        record_digest: "ab".repeat(32),
        revision: 3,
    };
    snapshot.as_of_unix = 30;
    snapshot.source = ExportSource::System;
    snapshot.installed = true;
    snapshot.health = ReadState::Readable;
    snapshot.health_stale = Some(false);
    snapshot.health_schema_version = Some(1);
    snapshot.health_written_unix = Some(28);
    snapshot.warden = WardenState::Enabled;
    snapshot.findings_state = ReadState::Readable;
    snapshot.findings.push(FindingRow {
        id: FINDING.into(),
        rule: "unexpected.exec".into(),
        severity: "high".into(),
        observed_unix: 25,
        summary: "untrusted source text".into(),
        instance: Some(SENTINEL.into()),
        sequence: Some(5),
        scope_obfuscated: false,
        basis: None,
        sensor: Some("exec".into()),
        record_digest: Some(ticket.record_digest.clone()),
        containment: None,
        attribution: Some(FindingAttribution {
            uid: Some(1001),
            process: None,
            cgroup: None,
        }),
        origin: Some(FindingOrigin {
            facts: vec![OriginFact {
                kind: OriginKind::Service,
                value: Some("unit.service".into()),
                certainty: OriginCertainty::Derived,
                reason: None,
            }],
            first_seen_unix: Some(25),
            occurrences: Some(1),
        }),
    });
    snapshot.inbox = Some(InboxPage {
        owner_epoch: ticket.owner_epoch.clone(),
        source_current: true,
        coverage_gap: false,
        skipped_unattributed: 0,
        open_incidents: None,
        queued: 7,
        in_flight: 3,
        pending_total: 12,
        as_of_unix: 30,
        questions: vec![QuestionRow {
            ticket: ticket.clone(),
            severity: "high".into(),
            sensor: "exec".into(),
            uid: Some(1001),
            cgroup_kid: Some(77),
            asked_unix: 27,
            expires_unix: 55,
        }],
        recent_answers: Vec::new(),
        journal: None,
        question_next: None,
        question_gap: false,
        receipt: None,
        answer_scope: Some("1a".repeat(32)),
        terminal_committed: None,
        terminal: Vec::new(),
    });
    snapshot.assignments.push(AssignedIncident {
        finding_id: FINDING.into(),
        record_digest: ticket.record_digest.clone(),
        rule: "unexpected.exec".into(),
        assistant_instance: "primary".into(),
        assistant_name: "Mira".into(),
        source: "cd".repeat(32),
        coordinator_epoch: 7,
        sentinel: SENTINEL.into(),
        sequence: 5,
        assignment_revision: 23,
        grant_revision: 24,
        expires_unix: 54,
        advice: AssignmentAdvice::AwaitingOwner,
        ticket: Some(ticket),
    });
    snapshot
}

#[test]
fn rejects_stale_mixed_or_ambiguous_evidence() -> Result<(), crate::PortError> {
    let original = example();
    original.validate()?;
    for case in 0..15 {
        let mut s = original.clone();
        let inbox = s.inbox.as_mut().unwrap();
        let row = &mut s.assignments[0];
        match case {
            0 => row.assignment_revision = row.grant_revision,
            1 => row.sentinel = OWNER.into(),
            2 => row.sequence += 1,
            3 => row.record_digest = "ef".repeat(32),
            4 => row.rule = "different".into(),
            5 => row.expires_unix = 30,
            6 => row.expires_unix = 56,
            7 => row.ticket = None,
            8 => row.advice = AssignmentAdvice::InspectControls,
            9 => inbox.coverage_gap = true,
            10 => inbox.questions[0].ticket.revision += 1,
            11 => s.health_stale = Some(true),
            12 => s.findings[0].sensor = None,
            13 => s.findings.push(s.findings[0].clone()),
            _ => s.assignments.push(s.assignments[0].clone()),
        }
        assert!(s.validate().is_err(), "accepted invalid case {case}");
    }
    let mut mixed = original;
    let mut extra = mixed.assignments[0].clone();
    extra.source = "ef".repeat(32);
    extra.sequence += 1;
    extra.advice = AssignmentAdvice::MonitorOnly;
    extra.ticket = None;
    let mut other = mixed.findings[0].clone();
    other.sequence = Some(extra.sequence);
    mixed.findings.push(other);
    mixed.assignments.push(extra);
    assert!(mixed.validate().is_err());
    Ok(())
}

#[test]
fn assignment_only_queries_are_closed_and_never_expose_unrelated_state()
-> Result<(), Box<dyn std::error::Error>> {
    let mut request = SnapshotRequest::assigned();
    request.validate()?;
    request.include_verdicts = true;
    assert!(request.validate().is_err());
    assert_eq!(serde_json::to_string(&SnapshotRequest::default())?, "{}");
    let mut source = example();
    let mut foreign = source.findings[0].clone();
    foreign.sequence = Some(9);
    foreign.rule = "foreign".into();
    source.findings.push(foreign);
    source.owner_status = Some("private status".into());
    source.dispatcher = Some(DispatcherView {
        state: DispatcherState::Following,
        since_unix: None,
        stop: None,
        gap: None,
        gaps_total: 2,
        skipped_lines_total: 1,
    });
    source.history = Some(HistoryPage {
        rows: Vec::new(),
        next_before: None,
        cursor_lost: false,
        total: 0,
        oldest_unix: None,
        unreadable_lines: 0,
        complete: true,
    });
    let only = source.clone().into_assignment_view()?;
    assert!(only.dispatcher.is_none());
    assert!(only.history.is_none());
    assert_eq!(only.assignments, source.assignments);
    assert_eq!(only.findings.len(), 1);
    assert!(only.findings[0].summary.is_empty());
    assert_eq!(only.findings[0].attribution, None);
    assert_eq!(only.findings[0].origin, None);
    assert_eq!(only.warden, WardenState::Unknown);
    let inbox = only.inbox.as_ref().unwrap();
    assert!(inbox.answer_scope.is_none());
    assert_eq!(inbox.pending_total, 1);
    assert_eq!(inbox.queued, 0);
    assert_eq!(inbox.questions[0].uid, None);
    assert_eq!(inbox.questions[0].cgroup_kid, None);
    assert_eq!(only, only.clone().into_assignment_view()?);
    let encoded = serde_json::to_string(&only)?;
    for marker in ["untrusted", "foreign", "private status", "unit.service"] {
        assert!(!encoded.contains(marker));
    }
    source.assignments.clear();
    assert_eq!(
        source.into_assignment_view()?,
        empty().into_assignment_view()?
    );
    Ok(())
}
