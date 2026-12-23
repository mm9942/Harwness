use super::*;
use std::os::unix::fs::PermissionsExt as _;

pub(super) fn state() -> State {
    State {
        version: VERSION,
        plane: RolloverPlane::Client,
        service: CLIENT_ONION_SERVICE.into(),
        scope: [1; 32],
        plan: [2; 32],
        boot: [3; 32],
        seq: 0,
        generation: 2,
        active_generation: 1,
        checkpoint: [4; 32],
        offer_lifetime_ms: 60_000,
        drain_ms: 30_000,
        phase: Phase::Ready,
        paused: false,
        not_before_ms: None,
        offer_expires_ms: None,
        stage_until_ms: None,
        drain_until_ms: None,
        staged: false,
        confirmed: false,
        commit_requested: false,
        abort_requested: false,
        forced_retirement: false,
        emergency: false,
        additional: (0, 0, 0),
        pending_exports: None,
    }
}

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

#[test]
fn operator_leases_and_persistence_refuse_another_controller_and_scope() -> TestResult {
    let dir = tempfile::tempdir()?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    let directory = Directory(PrivateDirectory::open(dir.path())?);
    let lease = directory.acquire()?;
    assert!(directory.acquire().is_err());
    directory.initialize(state())?;
    assert!(directory.online()?);
    {
        let mut transition = directory.lock()?;
        transition.state.paused = true;
        transition.save()?;
    }
    drop(lease);
    assert!(!directory.online()?);
    let _next = directory.acquire()?;
    let mut restarted = state();
    restarted.boot = [5; 32];
    directory.initialize(restarted.clone())?;
    assert!(directory.lock()?.state.paused);
    restarted.plane = RolloverPlane::Internal;
    assert!(directory.initialize(restarted).is_err());
    {
        let mut guard = directory.lock()?;
        guard.state.emergency = true;
        guard.save()?;
    }
    assert!(directory.initialize(state()).is_err());
    Ok(())
}

#[test]
fn restarted_controller_does_not_inherit_stale_commit_consent() -> TestResult {
    let dir = tempfile::tempdir()?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    let directory = Directory(PrivateDirectory::open(dir.path())?);
    let _lease = directory.acquire()?;
    let mut previous = state();
    previous.phase = Phase::Staged;
    previous.commit_requested = true;
    directory.initialize(previous)?;
    let mut next = state();
    next.boot = [6; 32];
    next.phase = Phase::Interrupted;
    directory.initialize(next)?;
    assert!(!directory.lock()?.state.commit_requested);
    Ok(())
}

#[test]
fn only_a_recorded_and_confirmed_retirement_is_settled() {
    let mut active = state();
    active.active_generation = active.generation;
    active.drain_until_ms = Some(500);
    active.confirmed = true;
    for phase in [Phase::Draining, Phase::AwaitingRetirement] {
        active.phase = phase;
        assert!(!active.clone().settled_retirement(600));
    }
    active.phase = Phase::Retired;
    assert!(!active.clone().settled_retirement(499));
    assert!(active.clone().settled_retirement(500));
    active.additional = (1, 1, 0);
    assert!(!active.clone().settled_retirement(600));
    active.additional = (1, 1, 1);
    active.emergency = true;
    assert!(!active.settled_retirement(600));
}
