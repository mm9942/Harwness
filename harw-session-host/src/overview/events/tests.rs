use super::*;
use harw_protocol::channel::JobProgress;

#[test]
fn a_newer_job_and_another_audience_cannot_inherit_a_click()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let temp = tempfile::tempdir()?;
    let store = Arc::new(JobStore::new(temp.path()));
    let tenant = TenantId::try_from_str("owner-tenant")?;
    let target = crate::overview::tests::fixture_job(
        &tenant,
        "work-id",
        JobKind::Worker,
        serde_json::json!({"task":"review"}),
    )?;
    store.admit(&target)?;
    let overview = Overview::new(Some(Arc::clone(&store)), None);
    let phone = ContentDigest::of(b"phone");
    let laptop = ContentDigest::of(b"laptop");
    let actor = ApprovalActor::Operator {
        id: "operator".to_owned(),
    };
    let request = JobsListParams {
        states: vec![],
        limit: Some(1),
    };
    let table = overview.job_table(Some(&tenant), &request, phone)?;
    let expected = table
        .cursors
        .first()
        .cloned()
        .ok_or("missing observation")?;
    let events = JobEvents {
        work_id: target.job.id.clone(),
        after: Some(expected.clone()),
    };
    let no_change = overview.job_events(Some(&tenant), phone, &events)?;
    assert_eq!(no_change.progress, JobProgress::Unchanged);
    assert!(overview.job_events(Some(&tenant), laptop, &events).is_err());
    let control = JobControl {
        expected,
        action: JobAction::Cancel,
        client_msg_id: "stop-1".into(),
    };
    assert!(
        overview
            .job_control(Some(&tenant), laptop, &actor, &control)
            .is_err()
    );
    let foreign = TenantId::try_from_str("other-tenant")?;
    assert!(
        overview
            .job_control(Some(&foreign), phone, &actor, &control)
            .is_err()
    );
    let receipt = overview.job_control(Some(&tenant), phone, &actor, &control)?;
    assert!(receipt.ok);
    assert_eq!(
        receipt.data.ok_or("no control receipt")?["request"],
        "stop-1"
    );
    let changed = overview.job_events(Some(&tenant), phone, &events)?;
    assert_eq!(changed.cursor.revision, control.expected.revision + 1);
    assert!(
        overview
            .job_control(Some(&tenant), phone, &actor, &control)
            .is_err()
    );
    assert_eq!(store.get(&target.job.id)?.revision, changed.cursor.revision);
    Ok(())
}
