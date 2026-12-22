use super::*;
use crate::dod::{self, AssignedIncident, AssignmentAdvice, ExportSource, ReadState, Snapshot};
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn scope(node: &str, tenant: &str, user: &str, issued: u64) -> TestResult<OverviewScope> {
    OverviewScope::from_membership(
        (node, ContentDigest::of(node.as_bytes()).as_bytes()),
        (tenant, user),
        ("phone", "device", &[4; 32]),
        issued,
    )
    .ok_or_else(|| "scope".into())
}

#[test]
fn same_label_never_joins_sources_and_issuer_pins_exact_memberships() -> TestResult {
    let first = scope("node-a", "team", "alice", 1)?;
    let next = scope("node-b", "team", "alice", 7)?;
    let third = scope("node-c", "team", "alice", 8)?;
    let foreign = scope("node-d", "other", "alice", 1)?;
    assert!(!first.admits_peer(&next));
    let owner = first.reference();
    let first = first.with_peers(&owner, &[next.reference(), foreign.reference()])?;
    assert!(first.admits_peer(&next));
    assert!(!first.admits_peer(&foreign));
    assert!(!first.admits_peer(&scope("node-b", "team", "alice", 8)?));
    assert!(!first.admits_peer(&scope("node-b", "team", "bob", 7)?));
    assert!(!first.matches_publisher("node-b", ContentDigest::of(b"node-a").as_bytes()));
    let renewed = scope("node-a", "team", "alice", 2)?;
    assert!(renewed.with_peers(&owner, &[next.reference()]).is_err());
    let selected = next.reference();
    let next = next.with_peers(&selected, &[third.reference()])?;
    assert!(first.admits_peer(&next) && next.admits_peer(&third));
    assert!(!first.admits_peer(&third));
    let wire = serde_json::to_string(&first)?;
    for value in ["node-a", "node-b", "team", "alice", "phone", "device"] {
        assert!(!wire.contains(value));
    }
    Ok(())
}

#[test]
fn unassigned_projection_is_uniform_and_rejects_unsolicited_metadata() -> TestResult {
    let mut snapshot = Snapshot::no_assignments();
    snapshot.installed = true;
    snapshot.as_of_unix = 22;
    snapshot.owner_status = Some("do not export".into());
    let summary = OverviewSummary::from_snapshot(snapshot, true)?;
    assert_eq!(
        summary.clone().into_display(true)?,
        Snapshot::no_assignments()
    );
    let mut forged = serde_json::to_value(&summary)?;
    forged["as_of_unix"] = json!(22);
    assert!(
        serde_json::from_value::<OverviewSummary>(forged)?
            .into_display(true)
            .is_err()
    );
    let mut forged = serde_json::to_value(&summary)?;
    forged["application"] = json!({"host_epoch":1});
    assert!(serde_json::from_value::<OverviewSummary>(forged).is_err());
    let scope = scope("node-a", "team", "alice", 1)?;
    let reply = OverviewReply {
        scope,
        summary: Some(summary),
    };
    assert!(reply.validate_for(&OverviewRequest::Bind {}).is_err());
    assert!(
        reply
            .validate_for(&OverviewRequest::Read {
                expected: "ab".repeat(32),
                assignments_only: true
            })
            .is_err()
    );
    reply.validate_for(&OverviewRequest::Read {
        expected: reply.scope.reference(),
        assignments_only: true,
    })?;
    Ok(())
}

fn source() -> Snapshot {
    let make_id = || harw_types::SessionId::new().as_str().to_owned();
    let ticket = dod::QuestionTicket {
        owner_epoch: make_id(),
        finding_id: make_id(),
        record_digest: "ab".repeat(32),
        revision: 4,
    };
    let mut view = Snapshot::no_assignments();
    view.source = ExportSource::System;
    view.installed = true;
    view.as_of_unix = 49;
    view.health = ReadState::Readable;
    view.health_written_unix = Some(47);
    view.health_stale = Some(false);
    view.health_schema_version = Some(1);
    view.findings_state = ReadState::Readable;
    view.findings_complete = true;
    view.findings_retained_total = Some(2);
    view.findings_retained_severity = Some(dod::SeverityCounts {
        medium: 2,
        ..Default::default()
    });
    view.sensors.push(dod::SensorRow {
        id: "sensor".into(),
        state: dod::SensorState::Bound,
        last_ok_unix: Some(44),
        readings: 1,
        errors: 3,
        readings_reported: true,
        errors_reported: true,
        reason: Some("private".into()),
        detail: Some(dod::SensorDetail {
            capability: Some("private-capability".into()),
            ..Default::default()
        }),
    });
    let row = AssignedIncident {
        finding_id: ticket.finding_id.clone(),
        record_digest: ticket.record_digest.clone(),
        rule: "unexpected.exec".into(),
        assistant_instance: "personal".into(),
        assistant_name: "Editor".into(),
        source: "cd".repeat(32),
        coordinator_epoch: 8,
        sentinel: make_id(),
        sequence: 5,
        assignment_revision: 4,
        grant_revision: 6,
        expires_unix: 55,
        advice: AssignmentAdvice::AwaitingOwner,
        ticket: Some(ticket.clone()),
    };
    let mut finding = dod::FindingRow {
        id: row.finding_id.clone(),
        rule: row.rule.clone(),
        severity: "medium".into(),
        observed_unix: 42,
        summary: "private".into(),
        instance: Some(row.sentinel.clone()),
        sequence: Some(row.sequence),
        scope_obfuscated: false,
        basis: None,
        sensor: Some("sensor".into()),
        record_digest: Some(row.record_digest.clone()),
        containment: None,
        attribution: Some(dod::FindingAttribution {
            uid: Some(1001),
            process: None,
            cgroup: None,
        }),
        origin: Some(dod::FindingOrigin {
            facts: vec![dod::OriginFact {
                kind: dod::OriginKind::User,
                value: Some("private".into()),
                certainty: dod::OriginCertainty::Observed,
                reason: None,
            }],
            first_seen_unix: Some(42),
            occurrences: None,
        }),
    };
    view.findings.push(finding.clone());
    finding.id = make_id();
    finding.rule = "unassigned.rule".into();
    finding.sequence = Some(6);
    view.findings.push(finding);
    view.assignments.push(row);
    view.inbox = Some(dod::InboxPage {
        owner_epoch: ticket.owner_epoch.clone(),
        source_current: true,
        coverage_gap: false,
        skipped_unattributed: 0,
        queued: 3,
        in_flight: 1,
        open_incidents: Some(3),
        pending_total: 1,
        as_of_unix: 49,
        questions: vec![dod::QuestionRow {
            ticket,
            severity: "medium".into(),
            sensor: "sensor".into(),
            uid: Some(4),
            cgroup_kid: None,
            asked_unix: 43,
            expires_unix: 55,
        }],
        recent_answers: vec![],
        journal: None,
        question_next: None,
        question_gap: false,
        receipt: None,
        answer_scope: Some("ad".repeat(32)),
        terminal_committed: None,
        terminal: vec![],
    });
    view.dispatcher = Some(dod::DispatcherView {
        state: dod::DispatcherState::Following,
        since_unix: None,
        stop: None,
        gap: None,
        gaps_total: 0,
        skipped_lines_total: 0,
    });
    view.history = Some(dod::HistoryPage {
        rows: Vec::new(),
        next_before: None,
        cursor_lost: false,
        total: 0,
        oldest_unix: None,
        unreadable_lines: 0,
        complete: true,
    });
    view
}

#[test]
fn assignment_evidence_survives_without_action_or_sensor_detail() -> TestResult {
    for only in [false, true] {
        let summary = OverviewSummary::from_snapshot(source(), only)?;
        let wire = serde_json::to_string(&summary)?;
        for absent in [
            "private",
            "ticket",
            "receipt",
            "questions",
            "answer_scope",
            "unassigned.rule",
            "cgroup_kid",
            "attribution",
            "origin",
            "dispatcher",
            "history",
        ] {
            assert!(!wire.contains(absent));
        }
        let mut bad = serde_json::to_value(&summary)?;
        bad["assignments"][0]["ticket"] = json!({});
        assert!(serde_json::from_value::<OverviewSummary>(bad).is_err());
        for field in ["question_gap", "coverage_gap", "pending_total"] {
            let mut bad = serde_json::to_value(&summary)?;
            bad["inbox"][field] = if field == "pending_total" {
                json!(0)
            } else {
                json!(true)
            };
            assert!(
                serde_json::from_value::<OverviewSummary>(bad)?
                    .into_display(only)
                    .is_err()
            );
        }
        let mut bad = serde_json::to_value(&summary)?;
        bad["health_written_unix"] = json!(50);
        assert!(
            serde_json::from_value::<OverviewSummary>(bad)?
                .into_display(only)
                .is_err()
        );
        if only {
            for absent in [
                "queued",
                "in_flight",
                "open_incidents",
                "findings_retained_severity",
            ] {
                assert!(!wire.contains(absent));
            }
        }
        let display = serde_json::from_str::<OverviewSummary>(&wire)?.into_display(only)?;
        assert_eq!(display.sensors.len(), usize::from(!only));
        assert_eq!(display.findings_retained_total, (!only).then_some(2));
        assert_eq!(
            display
                .findings_retained_severity
                .map(|counts| counts.medium),
            (!only).then_some(2)
        );
        assert_eq!(display.findings.len(), 1);
        assert!(display.findings[0].summary.is_empty());
        assert!(display.findings[0].attribution.is_none());
        assert!(display.findings[0].origin.is_none());
        assert!(display.dispatcher.is_none() && display.history.is_none());
        assert!(display.sensors.iter().all(|row| row.detail.is_none()));
        assert_eq!(
            display.assignments[0].advice,
            AssignmentAdvice::AwaitingOwner
        );
        assert!(display.assignments[0].ticket.is_none());
        let inbox = display.inbox.as_ref().ok_or("missing count")?;
        assert_eq!(
            (inbox.queued, inbox.in_flight),
            if only { (0, 0) } else { (3, 1) }
        );
        assert_eq!(inbox.open_incidents, (!only).then_some(3));
        assert!(
            inbox.questions.is_empty() && inbox.receipt.is_none() && inbox.answer_scope.is_none()
        );
        // Ordinary alerts retain the stricter contract for actionable advice.
        assert!(display.validate().is_err());
    }
    Ok(())
}

#[test]
fn full_totals_require_checked_counts_and_cover_each_disclosed_assignment() -> TestResult {
    let wire = serde_json::to_value(OverviewSummary::from_snapshot(source(), false)?)?;
    for mutation in 0..6 {
        let mut bad = wire.clone();
        match mutation {
            0 => bad["findings_retained_total"] = json!(null),
            1 => bad["findings_retained_severity"]["medium"] = json!(1),
            2 => bad["findings_retained_severity"]["critical"] = json!(u64::MAX),
            3 => {
                bad["findings_retained_severity"]["medium"] = json!(0);
                bad["findings_retained_severity"]["high"] = json!(2);
            }
            4 => bad["inbox"]["open_incidents"] = json!(6),
            _ => bad["inbox"]["queued"] = json!(null),
        }
        assert!(
            serde_json::from_value::<OverviewSummary>(bad)?
                .into_display(false)
                .is_err()
        );
    }
    let mut legacy = wire;
    legacy
        .as_object_mut()
        .ok_or("summary")?
        .remove("findings_retained_severity")
        .ok_or("missing severity")?;
    for key in ["queued", "in_flight", "open_incidents"] {
        legacy["inbox"]
            .as_object_mut()
            .ok_or("inbox")?
            .remove(key)
            .ok_or("missing counter")?;
    }
    let display = serde_json::from_value::<OverviewSummary>(legacy)?.into_display(false)?;
    assert_eq!(display.findings_retained_total, Some(2));
    assert!(display.findings_retained_severity.is_none());
    assert!(display.inbox.ok_or("inbox")?.open_incidents.is_none());
    Ok(())
}

#[test]
fn assigned_reads_reject_owner_counters_and_full_reads_preserve_absent_inbox() -> TestResult {
    let original = source();
    let full = serde_json::to_value(OverviewSummary::from_snapshot(original.clone(), false)?)?;
    let assigned = serde_json::to_value(OverviewSummary::from_snapshot(original, true)?)?;
    for field in [
        "open_incidents",
        "queued",
        "in_flight",
        "findings_retained_severity",
    ] {
        let mut bad = assigned.clone();
        if field == "findings_retained_severity" {
            bad[field] = full[field].clone();
        } else {
            bad["inbox"][field] = json!(0);
        }
        assert!(
            serde_json::from_value::<OverviewSummary>(bad)?
                .into_display(true)
                .is_err()
        );
    }
    let mut injected = assigned;
    injected["inbox"] = full["inbox"].clone();
    assert!(
        serde_json::from_value::<OverviewSummary>(injected)?
            .into_display(true)
            .is_err()
    );
    let mut no_inbox = source();
    no_inbox.inbox = None;
    no_inbox.assignments.clear();
    let summary = OverviewSummary::from_snapshot(no_inbox, false)?;
    assert!(summary.negotiated(false, false));
    let display = summary.into_display(false)?;
    assert!(display.inbox.is_none());
    assert_eq!(
        display.findings_retained_severity.ok_or("counts")?.total(),
        Some(2)
    );
    Ok(())
}
