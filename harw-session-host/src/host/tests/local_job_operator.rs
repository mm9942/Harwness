use super::*;
use std::sync::atomic::AtomicBool;

#[tokio::test]
async fn local_job_operator_requires_hello_caps_and_live_transport() -> TestResult {
    let f = fixture()?;
    let mut operator = f.host.connect(local(42, PermissionTier::Operator))?;
    assert!(operator.local_job_operator_visit().is_err());
    hello(&operator).await?;
    let first = operator.local_job_operator_visit()?;
    let foreign_host = fixture()?;
    assert!(first.belongs_to(&f.host));
    assert!(!first.belongs_to(&foreign_host.host));
    let identity = first.current_identity().ok_or("identity")?;
    assert_eq!(identity.principal.id(), "uid:42");
    assert!(identity.tenant.is_none());

    let live = Arc::new(AtomicBool::new(true));
    let pin = Arc::clone(&live);
    operator.bind_transport_admission(Arc::new(move || pin.load(Ordering::Acquire)));
    assert!(first.current_identity().is_none());
    let visit = operator.local_job_operator_visit()?;
    assert!(visit.current_identity().is_some());
    let count = std::sync::atomic::AtomicUsize::new(0);
    visit.with_local_decision_fence(&f.host, |_| {
        count.fetch_add(1, Ordering::SeqCst);
    })?;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(visit.with_local_decision_fence(&foreign_host.host, |_| {
        count.fetch_add(1, Ordering::SeqCst);
    }).is_err());
    live.store(false, Ordering::Release);
    assert!(visit.current_identity().is_none());
    assert!(operator.local_job_operator_visit().is_err());
    assert!(visit.with_local_decision_fence(&f.host, |_| {
        count.fetch_add(1, Ordering::SeqCst);
    }).is_err());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    live.store(true, Ordering::Release);
    assert!(visit.current_identity().is_none());

    let observer = connect(&f.host, local(42, PermissionTier::Observer)).await?;
    assert!(observer.local_job_operator_visit().is_err());
    let narrowed = f.host.connect(local(42, PermissionTier::Owner))?;
    narrowed.hello(HelloParams {
        client_label: "test".into(),
        wire_minor: 1,
        features: Vec::new(),
        requested_caps: Some(ClientCaps::OBSERVE),
    }).await?;
    assert!(narrowed.local_job_operator_visit().is_err());

    let standalone = f.host.connect_tool_agent(local(42, PermissionTier::Operator))?;
    hello(&standalone).await?;
    assert!(standalone.local_job_operator_visit().is_err());

    let tenant = TenantId::from_str("fixture-tenant");
    let scoped_operator = connect(&f.host, scoped(42, PermissionTier::Operator, &tenant)).await?;
    let scoped_visit = scoped_operator.local_job_operator_visit()?;
    assert_eq!(scoped_visit.current_identity().and_then(|id| id.tenant.as_ref()), Some(&tenant));
    drop(scoped_operator);
    assert!(scoped_visit.current_identity().is_none());

    let revoked = connect(&f.host, local(41, PermissionTier::Operator)).await?;
    let revoked_visit = revoked.local_job_operator_visit()?;
    f.host.revoke_connection(revoked.identity().connection);
    assert!(revoked_visit.current_identity().is_none());

    let owner = connect(&f.host, local(42, PermissionTier::Owner)).await?;
    let retired = owner.local_job_operator_visit()?;
    f.host.drain(1000);
    assert!(retired.current_identity().is_none());
    assert!(owner.local_job_operator_visit().is_err());
    Ok(())
}
