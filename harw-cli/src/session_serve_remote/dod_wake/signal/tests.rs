use super::*;
use harw_protocol::dod::{
    DispatchEventRow, DispatchJournalPage, FindingRow, HealthCoverage, InboxPage, MAX_FINDINGS,
    MAX_QUESTIONS, QuestionRow, QuestionTicket, SensorRow, WardenState,
};
use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseAuditRow};

const NOW: i64 = 10_000;
const OWNER: &str = "16d5949d-143d-4c98-b1b4-431149c28e0d";
const INSTANCE: &str = "0b9517ec-2512-4c75-84a4-9668e3282139";

fn snapshot() -> Snapshot {
    Snapshot {
        assignments: Vec::new(),
        assigned_details: Vec::new(),
        as_of_unix: NOW,
        source: ExportSource::System,
        installed: true,
        warden: WardenState::Unknown,
        health: ReadState::Readable,
        health_schema_version: Some(SCHEMA_V1),
        health_written_unix: Some(NOW - 1),
        health_stale: Some(false),
        sensors: Vec::new(),
        expected_sensors: None,
        sensors_truncated: false,
        probes: None,
        coverage: None,
        findings_state: ReadState::Readable,
        findings_complete: true,
        findings_retained_total: None,
        findings_retained_severity: None,
        application: None,
        defense_audit: None,
        defense_audit_unreadable: false,
        verified_empty: false,
        owner_status: None,
        dispatcher: None,
        findings: Vec::new(),
        verdicts: None,
        feed_head: None,
        feed: None,
        inbox: Some(InboxPage {
            owner_epoch: OWNER.into(),
            source_current: true,
            coverage_gap: false,
            skipped_unattributed: 0,
            open_incidents: None,
            queued: 0,
            in_flight: 0,
            pending_total: 0,
            as_of_unix: NOW,
            questions: Vec::new(),
            recent_answers: Vec::new(),
            journal: None,
            question_next: None,
            question_gap: false,
            receipt: None,
            answer_scope: None,
            terminal_committed: None,
            terminal: Vec::new(),
        }),
        history: None,
    }
}

fn current(snapshot: &Snapshot) -> Observation {
    observe(snapshot, snapshot.as_of_unix).expect("current owner projection")
}

fn finding(sequence: u64, severity: &str) -> FindingRow {
    FindingRow {
        id: format!("020519da-184a-4041-b018-{sequence:012x}"),
        rule: "rule".into(),
        severity: severity.into(),
        observed_unix: NOW,
        summary: "private".into(),
        instance: Some(INSTANCE.into()),
        sequence: Some(sequence),
        scope_obfuscated: false,
        basis: None,
        sensor: None,
        record_digest: Some(format!("{sequence:064x}")),
        containment: None,
        attribution: None,
        origin: None,
    }
}

fn question(revision: u64) -> QuestionRow {
    QuestionRow {
        ticket: QuestionTicket {
            owner_epoch: OWNER.into(),
            finding_id: "b2e79f9d-a32d-48df-81aa-15d8677ff9dd".into(),
            record_digest: "ab".repeat(32),
            revision,
        },
        severity: "low".into(),
        sensor: "network".into(),
        uid: None,
        cgroup_kid: None,
        asked_unix: NOW - 60,
        expires_unix: NOW + 60,
    }
}

#[test]
fn repeats_removals_and_reordering_do_not_wake() {
    let mut page = snapshot();
    let empty = current(&page);
    page.findings = vec![
        finding(3, "critical"),
        finding(2, "high"),
        finding(1, "medium"),
    ];
    let first = current(&page);
    assert_eq!(first.occurrences.len(), 2);
    let batch = first.added_since(&empty).expect("two urgent additions");
    assert!(first.added_since(&first).is_none());
    page.findings.reverse();
    page.findings[1].summary = "changed presentation".into();
    let reordered = current(&page);
    assert_eq!(reordered.added_since(&empty), Some(batch));
    assert!(reordered.added_since(&first).is_none());
    page.findings.pop();
    let reduced = current(&page);
    assert!(reduced.added_since(&first).is_none());
    let mut next = snapshot();
    next.findings.push(finding(4, "high"));
    let addition = current(&next);
    assert!(addition.added_since(&empty).is_some());
    assert_eq!(addition.added_since(&first), addition.added_since(&empty));
}

#[test]
fn unpositioned_unbound_historical_or_future_rows_are_silent() {
    let mut page = snapshot();
    page.findings = (1..=4).map(|id| finding(id, "critical")).collect();
    page.findings[0].instance = None;
    page.findings[0].sequence = None;
    page.findings[1].record_digest = None;
    page.findings[2].observed_unix -= MAX_HEALTH_AGE_SECS as i64 + 1;
    page.findings[3].observed_unix += 1;
    assert!(current(&page).occurrences.is_empty());
}

#[test]
fn expired_withdrawn_and_reopened_questions_use_the_exact_ticket() {
    let mut page = snapshot();
    let baseline = current(&page);
    let inbox = page.inbox.as_mut().unwrap();
    inbox.questions.push(question(1));
    inbox.pending_total = 1;
    let open = current(&page);
    let initial = open.added_since(&baseline).expect("new question");
    assert!(baseline.added_since(&open).is_none());
    page.inbox.as_mut().unwrap().questions[0] = question(2);
    let reopened = current(&page);
    assert_ne!(reopened.added_since(&open).expect("new revision"), initial);
    page.inbox.as_mut().unwrap().questions[0].expires_unix = NOW + 1;
    let expired = observe(&page, NOW + 1).unwrap();
    assert!(expired.questions.is_empty());
    assert!(expired.added_since(&baseline).is_none());
}

#[test]
fn withdrawing_from_a_full_page_does_not_wake_for_older_hidden_tickets() {
    let mut page = snapshot();
    let inbox = page.inbox.as_mut().unwrap();
    inbox.questions = (1..=MAX_QUESTIONS as u64).map(question).collect();
    inbox.pending_total = MAX_QUESTIONS as u32 + 1;
    let full = current(&page);
    let inbox = page.inbox.as_mut().unwrap();
    inbox.questions.remove(0);
    inbox.questions.push(question(MAX_QUESTIONS as u64 + 1));
    inbox.pending_total -= 1;
    assert!(current(&page).added_since(&full).is_none());
    page.as_of_unix += 1;
    let inbox = page.inbox.as_mut().unwrap();
    inbox.as_of_unix = NOW + 1;
    inbox.questions.last_mut().unwrap().asked_unix = NOW + 1;
    assert!(current(&page).added_since(&full).is_some());
}

#[test]
fn only_a_current_verified_bounded_owner_can_supply_a_baseline() {
    let mut page = snapshot();
    page.findings.push(finding(1, "high"));
    assert!(observe(&page, NOW - 1).is_none());
    assert!(observe(&page, NOW + MAX_CAPTURE_AGE_SECS as i64 + 1).is_none());
    for case in 0..12 {
        let mut bad = page.clone();
        match case {
            0 => bad.source = ExportSource::Unverified,
            1 => bad.installed = false,
            2 => bad.health_stale = Some(true),
            3 => bad.health_written_unix = Some(NOW - MAX_HEALTH_AGE_SECS as i64 - 1),
            4 => bad.health_written_unix = Some(NOW + 1),
            5 => bad.health_schema_version = None,
            6 => bad.findings_state = ReadState::Unreadable,
            7 => bad.inbox = None,
            8 => bad.inbox.as_mut().unwrap().source_current = false,
            9 => bad.inbox.as_mut().unwrap().as_of_unix = NOW + 1,
            10 => bad.inbox.as_mut().unwrap().question_gap = true,
            _ => bad.findings = vec![finding(2, "high"); MAX_FINDINGS + 1],
        }
        assert!(observe(&bad, NOW).is_none(), "case {case}");
    }
}

#[test]
fn owner_change_and_time_regression_rebaseline_silently() {
    let baseline = current(&snapshot());
    let mut page = snapshot();
    page.findings.push(finding(1, "high"));
    page.inbox.as_mut().unwrap().owner_epoch = INSTANCE.into();
    assert!(current(&page).added_since(&baseline).is_none());
    page.inbox.as_mut().unwrap().owner_epoch = OWNER.into();
    page.inbox.as_mut().unwrap().as_of_unix = NOW - 1;
    page.as_of_unix = NOW - 1;
    page.findings[0].observed_unix = NOW - 1;
    let regressed = current(&page);
    assert!(!regressed.occurrences.is_empty());
    assert!(regressed.added_since(&baseline).is_none());
}

#[test]
fn dispatcher_failures_are_coalesced_and_past_question_events_are_not_pending() {
    let mut page = snapshot();
    let baseline = current(&page);
    let event = |sequence, kind| DispatchEventRow {
        sequence,
        at_unix: NOW,
        kind,
        finding_id: Some(question(1).ticket.finding_id),
        job_id: None,
        related_job_id: None,
        incident_id: None,
        detail: Some("cause".into()),
        severity: None,
    };
    let mut old = event(1, DispatchEventKind::Starved);
    old.at_unix = 1;
    page.inbox.as_mut().unwrap().journal = Some(DispatchJournalPage {
        retained_total: 5,
        head_sequence: 5,
        next_sequence: 5,
        gap: false,
        more: false,
        rows: vec![
            old,
            event(2, DispatchEventKind::QuestionOpened),
            event(3, DispatchEventKind::QuestionWithdrawn),
            event(4, DispatchEventKind::Starved),
            event(5, DispatchEventKind::SourceGap),
        ],
    });
    let observed = current(&page);
    assert_eq!(observed.occurrences.len(), 2);
    assert!(observed.questions.is_empty());
    assert!(observed.added_since(&baseline).is_some());
    assert!(current(&page).added_since(&observed).is_none());
    page.inbox.as_mut().unwrap().journal.as_mut().unwrap().gap = true;
    assert!(current(&page).added_since(&baseline).is_none());
}

#[test]
fn explicit_coverage_loss_is_stable_across_counter_changes() {
    let mut page = snapshot();
    page.coverage = Some(HealthCoverage {
        filesystem: CoverageState::Available,
        advisory_db: CoverageState::Unknown,
        docker_cgroupfs: CoverageState::NotDetected,
        ipc_listener: CoverageState::Disabled,
        landlock: LandlockState::Unknown,
        landlock_requested_abi: None,
        landlock_effective_abi: None,
    });
    page.sensors.push(SensorRow {
        id: "net".into(),
        state: SensorState::Bound,
        last_ok_unix: Some(NOW - 1),
        readings: 1,
        errors: 0,
        readings_reported: true,
        errors_reported: true,
        reason: None,
        detail: None,
    });
    page.expected_sensors = Some(vec!["net".into()]);
    let baseline = current(&page);
    assert!(baseline.occurrences.is_empty());
    assert!(baseline.losses.is_empty());
    page.inbox.as_mut().unwrap().coverage_gap = true;
    let gap = current(&page);
    assert!(gap.added_since(&baseline).is_some());
    let mut recovered = page.clone();
    page.health_written_unix = Some(NOW);
    page.coverage.as_mut().unwrap().filesystem = CoverageState::Missing;
    page.coverage.as_mut().unwrap().landlock = LandlockState::Failed;
    page.sensors[0].state = SensorState::Retrying;
    let lost = current(&page);
    assert_eq!(lost.occurrences.len(), 1);
    assert_eq!(lost.losses.len(), 3);
    let first_loss = lost.added_since(&gap).expect("initial losses");
    page.as_of_unix += 1;
    page.inbox.as_mut().unwrap().as_of_unix = NOW + 1;
    page.health_written_unix = Some(NOW + 1);
    page.sensors[0].state = SensorState::Degraded;
    page.sensors[0].errors += 1;
    page.sensors[0].reason = Some("private detail".into());
    let unchanged = current(&page);
    assert!(unchanged.added_since(&lost).is_none());
    let mut missing = page.clone();
    missing.sensors.clear();
    assert_eq!(current(&missing).losses, unchanged.losses);
    missing.sensors_truncated = true;
    assert!(observe(&missing, NOW + 1).is_none());
    missing.expected_sensors = None;
    assert_eq!(current(&missing).losses.len(), 2);
    recovered.as_of_unix = NOW + 2;
    recovered.inbox.as_mut().unwrap().as_of_unix = NOW + 2;
    recovered.health_written_unix = Some(NOW + 2);
    let restored = current(&recovered);
    assert!(restored.added_since(&unchanged).is_none());
    page.as_of_unix = NOW + 3;
    page.inbox.as_mut().unwrap().as_of_unix = NOW + 3;
    page.health_written_unix = Some(NOW + 3);
    let later = current(&page);
    assert_ne!(
        later
            .added_since(&restored)
            .expect("a new loss after recovery"),
        first_loss,
    );
}

#[test]
fn only_recent_recorded_failures_in_a_valid_audit_can_wake() {
    let mut page = snapshot();
    let baseline = current(&page);
    let row = |id, issued_unix, outcome| DefenseAuditRow {
        record_digest: ContentDigest::of(&[id]),
        issued_unix,
        action: DefenseAction::Freeze,
        outcome,
    };
    page.defense_audit = Some(DefenseAudit::capture(
        NOW,
        false,
        vec![
            row(1, NOW, DefenseOutcome::RecordedExecution),
            row(2, NOW, DefenseOutcome::Unresolved),
            row(3, 1, DefenseOutcome::RecordedFailure),
            row(4, NOW, DefenseOutcome::RecordedFailure),
            row(5, NOW, DefenseOutcome::NoEffect),
        ],
    ));
    let selected = current(&page);
    assert_eq!(selected.occurrences.len(), 2);
    assert!(selected.added_since(&baseline).is_some());
    page.defense_audit.as_mut().unwrap().written_unix = NOW + 1;
    assert!(observe(&page, NOW).is_none());
}
