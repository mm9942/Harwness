use super::*;
use harw_job_runtime::JobCancellation;
use harw_types::{ApprovalActor, DeviceId, NodeId, TenantId, WorkspaceId};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(super) fn approved() -> ApprovedJob {
    let tenant = TenantId::from_str("tenant");
    let member = VerifiedUserMembership {
        user_id: "owner".into(),
        tenant: tenant.clone(),
        device: DeviceId::from_str("phone"),
        node: NodeId::from_str("phone"),
        key_fingerprint: [1; 32],
        issued_revision: 1,
    };
    ApprovedJob {
        member,
        scope: JobScope::new(
            tenant,
            WorkspaceId::from_str("work"),
            ApprovalActor::Operator { id: "device:phone".into() },
        ),
        id: WorkId::new(),
        binding: [2; 32],
        expires: Timestamp::MAX,
        tokens: 512,
        reviewed_stage: [3; 32],
        recipient: [4; 32],
    }
}

#[test]
fn replay_requires_the_same_live_approval() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    let mut job = approved();
    let submit = Request::Submit { job: job.id.clone() };
    job.handle(&store, &submit)?;
    let original = store.load(&job.id)?;
    job.handle(&store, &submit)?;
    job.binding = [3; 32];
    assert!(matches!(job.handle(&store, &submit), Err(HostError::Revoked)));
    job.binding = [2; 32];
    job.expires = Timestamp::MIN;
    assert!(matches!(job.handle(&store, &submit), Err(HostError::Revoked)));
    assert_eq!(original, store.load(&job.id)?);
    Ok(())
}

#[test]
fn cancellation_cannot_be_undone_by_submit() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    let job = approved();
    let submit = Request::Submit { job: job.id.clone() };
    job.handle(&store, &submit)?;
    store.cancel_job(&job.id, JobCancellation {
        cancelled_at: Timestamp::now(),
        cancelled_by: job.scope.submitter().clone(),
        reason: "owner withdrew".into(),
    })?;
    assert!(matches!(job.handle(&store, &submit), Err(HostError::Revoked)));
    assert_eq!(store.load(&job.id)?.job.state, JobState::Cancelled);
    Ok(())
}

#[test]
fn missing_app_grant_hides_even_an_existing_job() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    let job = approved();
    job.submit(&store)?;
    for id in [job.id, WorkId::new()] {
        assert!(matches!(mount::read_grant(&store, &id), Err(harw_protocol::PortError::Revoked)));
    }
    Ok(())
}

#[test]
fn client_cannot_supply_private_execution_fields() -> TestResult {
    let request = serde_json::json!({
        "action": "submit", "job": WorkId::new(), "claim_epoch": 1, "tokens": 999,
    });
    assert!(serde_json::from_value::<Request>(request).is_err());
    Ok(())
}

#[test]
fn controls_require_the_observed_revision_and_never_resurrect() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    let job = approved();
    let id = || job.id.clone();
    job.submit(&store)?;
    let revision = store.load(&id())?.revision;
    let paused = job.handle(&store, &Request::Pause { job: id(), revision })?;
    assert!(matches!(paused, Reply::Status { state: Status::Pending, .. }));
    let stale = Request::Resume { job: id(), revision };
    assert!(job.handle(&store, &stale).is_err());
    let revision = store.load(&id())?.revision;
    let resumed = job.handle(&store, &Request::Resume { job: id(), revision })?;
    assert!(matches!(resumed, Reply::Status { state: Status::Ready, .. }));
    let revision = store.load(&id())?.revision;
    let cancelled = job.handle(&store, &Request::Cancel { job: id(), revision })?;
    assert!(matches!(cancelled, Reply::Status { state: Status::Cancelled, .. }));
    assert!(job.handle(&store, &stale).is_err());
    Ok(())
}

#[test]
fn missing_reviewed_stage_denies_submission_before_creation() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    let mut job = approved();
    job.reviewed_stage = [0; 32];
    assert!(matches!(job.submit(&store), Err(HostError::Revoked)));
    assert!(store.load(&job.id).is_err());
    Ok(())
}
