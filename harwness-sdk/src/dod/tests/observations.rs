use super::*;
use harw_types::dod_audit::DefenseAudit;

#[test]
fn owner_incidents_and_retained_severity_are_independent_of_page_counts() -> TestResult {
    let visit = DodSourceIdentity(harw_types::SessionId::new());
    let mut raw = inbox(&recovery()?)?;
    let legacy = DodSnapshot::from_wire(raw.clone(), &visit, None, None, false);
    assert!(legacy.findings_retained_severity.is_none());
    assert_eq!(legacy.inbox.ok_or("missing inbox")?.open_incidents, None);

    raw.inbox.as_mut().ok_or("missing inbox")?.open_incidents = Some(0);
    raw.findings_retained_total = Some(15);
    raw.findings_retained_severity = Some(serde_json::from_value(json!({
        "critical": 1, "high": 2, "medium": 3, "low": 4, "info": 5, "other": 0
    }))?);
    let view = DodSnapshot::from_wire(raw, &visit, None, None, false);
    let page = view.inbox.ok_or("missing inbox")?;
    assert_eq!(page.pending_total, 1);
    assert_eq!(page.open_incidents, Some(0));
    assert!(view.findings.is_empty());
    let counts: crate::DodSeverityCounts =
        view.findings_retained_severity.ok_or("missing severity")?;
    assert_eq!(
        [
            counts.critical,
            counts.high,
            counts.medium,
            counts.low,
            counts.info,
            counts.other
        ],
        [1, 2, 3, 4, 5, 0],
    );
    Ok(())
}

#[test]
fn time_spent_reading_or_saving_can_retire_the_original_question() -> TestResult {
    let saved = recovery()?;
    let raw = inbox(&saved)?;
    assert!(eligible_at(&raw, &saved, true, Duration::from_secs(9)));
    assert!(!eligible_at(&raw, &saved, true, Duration::from_secs(10)));
    assert_eq!(
        question_lifetime(200, 201, Some(82), 300),
        Duration::from_secs(1)
    );
    assert_eq!(question_lifetime(200, 201, Some(80), 300), Duration::ZERO);
    assert_eq!(
        question_lifetime(200, 190, Some(158), 300),
        Duration::from_secs(20)
    );
    assert_eq!(question_lifetime(200, 200, Some(201), 300), Duration::ZERO);
    assert_eq!(question_lifetime(200, 200, None, 300), Duration::ZERO);
    let mut snapshot = projection()?;
    let cancel = ConnectCancellation::new();
    snapshot.bind_observation(Instant::now(), cancel.clone());
    let detached = snapshot
        .inbox
        .as_ref()
        .and_then(|inbox| inbox.questions.first())
        .ok_or("question missing")?
        .clone();
    assert!(detached.answer_available());
    cancel.cancel();
    assert!(!detached.answer_available());
    let mut delayed = projection()?;
    delayed.bind_observation(
        Instant::now() - Duration::from_secs(10),
        ConnectCancellation::new(),
    );
    assert!(!delayed.current_answer_available(0));
    Ok(())
}

fn projection() -> Result<DodSnapshot, Box<dyn std::error::Error>> {
    let saved = recovery()?;
    let mut raw = inbox(&saved)?;
    raw.health_schema_version = Some(1);
    raw.defense_audit = Some(DefenseAudit::capture(44, false, vec![]));
    raw.findings.push(wire::FindingRow {
        id: saved.request.ticket.finding_id.clone(),
        rule: "exec-writable-path".into(),
        severity: "high".into(),
        observed_unix: 31,
        summary: "fixture".into(),
        instance: Some(harw_types::SessionId::new().as_str().to_owned()),
        sequence: Some(5),
        scope_obfuscated: false,
        basis: None,
        sensor: Some("exec".into()),
        record_digest: Some(saved.request.ticket.record_digest.clone()),
        containment: Some(wire::LiveContainment {
            target_digest: "ab".repeat(32),
            observed_unix: 50,
            freeze_requested: Some(true),
            kernel_frozen: Some(false),
            warden_marker_present: Some(true),
            warden_hold_checked_unix: Some(46),
            warden_thaw_at_unix: Some(75),
            network_observed_unix: Some(32),
            network_generation: Some(3),
            network_ingress: Some(true),
            network_egress: None,
        }),
        attribution: None,
        origin: None,
    });
    let visit = DodSourceIdentity(harw_types::SessionId::new());
    Ok(DodSnapshot::from_wire(
        raw,
        &visit,
        None,
        Some("caller"),
        true,
    ))
}

#[test]
fn old_network_or_timer_never_erases_an_independent_freezer_sample() -> TestResult {
    let mut view = projection()?;
    assert!(view.current_answer_available(0));
    let live = view
        .current_containment(0)
        .ok_or("missing current sample")?;
    assert_eq!(live.warden_thaw_at_unix, Some(75));
    assert_eq!(live.kernel_frozen, Some(false));
    view.assignment_start = Instant::now() - Duration::from_secs(8);
    let no_timer = view.current_containment(0).ok_or("missing freezer")?;
    assert_eq!(no_timer.warden_hold_checked_unix, None);
    assert_eq!(no_timer.warden_thaw_at_unix, None);
    assert_eq!(no_timer.network_generation, Some(3));
    view.assignment_start = Instant::now() - Duration::from_secs(14);
    let no_rules = view.current_containment(0).ok_or("missing freezer")?;
    assert_eq!(no_rules.network_generation, None);
    assert_eq!(no_rules.network_observed_unix, None);
    assert_eq!(no_rules.network_ingress, None);
    assert_eq!(no_rules.freeze_requested, Some(true));
    assert!(!view.current_answer_available(0));
    assert_eq!(
        view.current_defense_audit_state(),
        DodDefenseAuditState::Verified
    );
    view.assignment_start = Instant::now() - Duration::from_secs(31);
    assert!(view.current_containment(0).is_none());
    assert_eq!(
        view.current_defense_audit_state(),
        DodDefenseAuditState::Stale
    );
    assert_eq!(view.current_health_stale(), Some(false));
    view.assignment_start = Instant::now() - Duration::from_secs(116);
    assert_eq!(view.current_health_stale(), Some(true));
    Ok(())
}

#[test]
fn projected_timer_expires_before_the_marker_and_bound_connection_can_retire() -> TestResult {
    let mut view = projection()?;
    view.findings[0]
        .containment
        .as_mut()
        .ok_or("sample")?
        .warden_thaw_at_unix = Some(52);
    view.assignment_start = Instant::now() - Duration::from_secs(3);
    let sample = view.current_containment(0).ok_or("missing freezer")?;
    assert_eq!(sample.warden_thaw_at_unix, None);
    assert_eq!(sample.warden_marker_present, Some(true));
    let cancelled = view.retirement.clone();
    cancelled.cancel();
    assert!(view.visit_retired());
    assert_eq!(view.current_health_stale(), None);
    assert_eq!(
        view.current_defense_audit_state(),
        DodDefenseAuditState::Missing
    );
    assert!(!view.current_inbox());
    assert!(!view.current_answer_available(0));
    assert!(view.current_containment(0).is_none());
    Ok(())
}
