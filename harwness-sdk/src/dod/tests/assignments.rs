use super::*;

fn assigned(source: &str) -> Result<DodSnapshot, Box<dyn std::error::Error>> {
    let raw = evidence(source)?;
    let visit = DodSourceIdentity(harw_types::SessionId::new());
    let mut snapshot =
        DodSnapshot::from_wire(raw.into_assignment_view()?, &visit, None, None, false);
    snapshot.assignments_supported = true;
    Ok(snapshot)
}

pub(in crate::dod) fn evidence(source: &str) -> Result<wire::Snapshot, Box<dyn std::error::Error>> {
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
        attribution: None,
        origin: None,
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
    Ok(raw)
}

#[test]
fn unrelated_single_host_visits_cannot_be_joined_even_with_distinct_incidents() -> TestResult {
    let one = assigned("ab")?;
    let two = assigned("cd")?;
    let replay = assigned("ab")?;
    assert!(DodAssignmentOverview::from_sources([&one, &replay]).is_err());
    assert!(DodAssignmentOverview::from_sources([&one, &two]).is_err());
    let overview = DodAssignmentOverview::from_sources([&one])?;
    assert_eq!(overview.sources_for_rule("unexpected.exec"), 1);
    assert_eq!(overview.incidents().count(), 1);
    for (_, question) in overview.incidents() {
        assert!(question.ok_or("ticket absent")?.recipient.is_none());
    }
    let row = one.current_assignments().next().ok_or("row absent")?;
    assert!(two.assigned_question(row).is_none());
    one.retirement.cancel();
    assert!(one.assigned_question(row).is_none());
    assert_eq!(overview.sources_for_rule("unexpected.exec"), 0);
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

/// The same visit with the context of its row, as a newer host sends it.
fn detailed() -> Result<DodSnapshot, Box<dyn std::error::Error>> {
    let mut raw = evidence("ab")?;
    let row = raw.assignments.first().ok_or("row absent")?;
    let detail = serde_json::from_value(json!({
        "incident": {"instance": row.sentinel, "sequence": row.sequence},
        "observed_unix": raw.as_of_unix,
        "candidate": {"state": "none_stored"},
        "evidence": {"answers_withheld": true},
        "prior": {"state": "not_granted"},
    }))?;
    raw.assigned_details.push(detail);
    let visit = DodSourceIdentity(harw_types::SessionId::new());
    let raw = raw.into_assignment_detail_view()?;
    let mut snapshot = DodSnapshot::from_wire(raw, &visit, None, None, false);
    snapshot.assignments_supported = true;
    Ok(snapshot)
}

#[test]
fn a_detail_belongs_to_a_current_row_of_a_read_which_asked_for_it() -> TestResult {
    let mut snapshot = detailed()?;
    let row = snapshot
        .current_assignments()
        .next()
        .ok_or("row absent")?
        .clone();
    assert!(!snapshot.assignment_details_supported);
    assert!(snapshot.assignment_detail(&row).is_none());
    snapshot.assignment_details_supported = true;
    let detail = snapshot.assignment_detail(&row).ok_or("detail absent")?;
    assert!(detail.evidence.answers_withheld);

    let mut changed = row.clone();
    changed.grant_revision += 1;
    assert!(snapshot.assignment_detail(&changed).is_none());
    let mut expired = snapshot.clone();
    expired.assignment_start = Instant::now() - Duration::from_secs(10);
    assert!(expired.assignment_detail(&row).is_none());
    snapshot.retirement.cancel();
    assert!(snapshot.assignment_detail(&row).is_none());
    Ok(())
}
