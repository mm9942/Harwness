use super::*;

fn assigned(source: &str) -> Result<DodSnapshot, Box<dyn std::error::Error>> {
    let saved = recovery()?;
    let mut raw = inbox(&saved)?;
    let ticket = saved.request.ticket;
    let sentinel = harw_types::SessionId::new().as_str().to_owned();
    raw.health_schema_version = Some(1);
    raw.findings.push(wire::FindingRow {
        id: ticket.finding_id.clone(),
        rule: "unexpected.exec".into(),
        severity: "medium".into(),
        observed_unix: 32,
        summary: "untrusted".into(),
        instance: Some(sentinel.clone()),
        sequence: Some(5),
        scope_obfuscated: false,
        basis: None,
        sensor: Some("exec".into()),
        record_digest: Some(ticket.record_digest.clone()),
        containment: None,
    });
    raw.assignments.push(AssignedIncident {
        finding_id: ticket.finding_id.clone(),
        record_digest: ticket.record_digest.clone(),
        rule: "unexpected.exec".into(),
        assistant_instance: "personal".into(),
        assistant_name: "Mira".into(),
        source: source.repeat(32),
        coordinator_epoch: 4,
        sentinel,
        sequence: 5,
        assignment_revision: 7,
        grant_revision: 9,
        expires_unix: 60,
        advice: AssignmentAdvice::AwaitingOwner,
        ticket: Some(ticket),
    });
    let visit = DodSourceIdentity(harw_types::SessionId::new());
    let mut snapshot =
        DodSnapshot::from_wire(raw.into_assignment_view()?, &visit, None, None, false);
    snapshot.assignments_supported = true;
    Ok(snapshot)
}

#[test]
fn correlation_needs_distinct_active_visits_and_cannot_answer() -> TestResult {
    let one = assigned("ab")?;
    let two = assigned("cd")?;
    let replay = assigned("ab")?;
    assert!(DodAssignmentOverview::from_sources([&one, &replay]).is_err());
    let overview = DodAssignmentOverview::from_sources([&one, &two])?;
    assert_eq!(overview.sources_for_rule("unexpected.exec"), 2);
    assert_eq!(overview.incidents().count(), 2);
    for (_, question) in overview.incidents() {
        assert!(question.ok_or("ticket absent")?.recipient.is_none());
    }
    let row = one.current_assignments().next().ok_or("row absent")?;
    assert!(two.assigned_question(row).is_none());
    one.retirement.cancel();
    assert!(one.assigned_question(row).is_none());
    assert_eq!(overview.sources_for_rule("unexpected.exec"), 1);
    two.retirement.cancel();
    assert_eq!(overview.incidents().count(), 0);
    Ok(())
}

#[test]
fn server_grant_and_visit_expiry_are_both_monotonic() -> TestResult {
    let mut snapshot = assigned("ab")?;
    snapshot.assignment_start = Instant::now() - Duration::from_secs(10);
    assert_eq!(snapshot.current_assignments().count(), 0);
    snapshot.assignments[0].expires_unix += 3600;
    snapshot.assignment_start = Instant::now() - MAX_VIEW_AGE;
    assert_eq!(snapshot.current_assignments().count(), 0);
    Ok(())
}
