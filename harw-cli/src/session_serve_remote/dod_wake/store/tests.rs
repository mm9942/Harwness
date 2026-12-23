use super::*;
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use tempfile::TempDir;

type Test = Result<(), Box<dyn std::error::Error>>;
const TOKEN: &str = "example-only-registration-token-for-local-store-tests";

fn binding() -> ContentDigest {
    ContentDigest::of(b"exact enrollment and grant")
}

fn consent() -> ContentDigest {
    ContentDigest::of(b"exact enrollment without a start")
}

fn private_dir() -> std::io::Result<TempDir> {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    Ok(root)
}

fn register(revision: u64) -> WakeRequest {
    WakeRequest::Register {
        expected_authority: binding().to_string(),
        expected_revision: revision,
        token: TOKEN.to_owned(),
    }
}

fn standing(authority: ContentDigest, revision: u64) -> WakeRequest {
    WakeRequest::RegisterStanding {
        expected_authority: authority.to_string(),
        expected_revision: revision,
        token: TOKEN.to_owned(),
    }
}

fn withdraw(revision: u64) -> WakeRequest {
    WakeRequest::Withdraw {
        expected_authority: binding().to_string(),
        expected_revision: revision,
    }
}

#[test]
fn inspection_and_every_write_require_an_actual_live_commit() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    for query in [WakeRequest::Inspect, register(0), withdraw(0)] {
        assert!(store.apply(query, &mut |_| Ok(())).is_err());
    }
    let visits = Cell::new(0);
    let mut visit = |action: &mut dyn FnMut() -> Result<(), PortError>| {
        visits.set(visits.get() + 1);
        assert!(matches!(store.revision(), Err(PortError::Busy(_))));
        action()
    };
    let empty = store.apply(WakeRequest::Inspect, &mut visit)?;
    assert!(empty.authority == binding().to_string() && empty.revision == 0);
    let active = store.apply(register(0), &mut visit)?;
    assert!(active.revision == 1 && active.expires_unix.is_some());
    assert_eq!(visits.get(), 2);
    assert!(
        store
            .apply(withdraw(1), &mut |_| Err(PortError::Revoked))
            .is_err()
    );
    assert_eq!(store.revision()?, Some(1));
    // Carrier loss after the rename has an uncertain reply. A retry with
    // the old expectation must fail even after the process is restarted.
    assert!(
        store
            .apply(withdraw(1), &mut |action| {
                action()?;
                Err(PortError::Revoked)
            })
            .is_err()
    );
    let restarted = Store::open(root.path(), binding(), consent())?;
    assert_eq!(restarted.revision()?, None);
    assert_eq!(
        restarted.apply(WakeRequest::Inspect, &mut local)?.revision,
        2
    );
    assert!(restarted.apply(register(1), &mut local).is_err());
    assert_eq!(restarted.apply(withdraw(2), &mut local)?.revision, 3);
    Ok(())
}

#[test]
fn a_changed_grant_fences_old_visits_and_forgets_the_token() -> Test {
    let root = private_dir()?;
    let old = Store::open(root.path(), binding(), consent())?;
    old.apply(register(0), &mut local)?;
    let new_binding = ContentDigest::of(b"another membership epoch");
    let current = Store::open(root.path(), new_binding, consent())?;
    let reply = current.apply(WakeRequest::Inspect, &mut local)?;
    assert_eq!(reply.authority, new_binding.to_string());
    assert!(reply.revision == 2 && reply.expires_unix.is_none());
    assert!(current.apply(register(2), &mut local).is_err());
    assert!(matches!(old.revision(), Err(PortError::Revoked)));
    assert!(old.apply(register(1), &mut local).is_err());
    let original = Store::open(root.path(), binding(), consent())?;
    assert_eq!(original.revision()?, None);
    assert!(original.apply(register(1), &mut local).is_err());
    Ok(())
}

#[test]
fn rotation_keeps_the_lease_and_only_exact_invalidations_take_effect() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    let before = now();
    let first = store.apply(register(0), &mut local)?;
    assert!(
        first
            .expires_unix
            .is_some_and(|t| t > before && t <= now() + MAX_WAKE_TTL_SECS)
    );
    let deadline = before + 600;
    {
        let mut slot = store.lock()?;
        let active = slot.state.registration.as_mut().ok_or_else(unavailable)?;
        active.expires_unix = deadline;
        slot.publish(&mut local)?;
    }
    let rotated = WakeRequest::Register {
        expected_authority: binding().to_string(),
        expected_revision: 1,
        token: "r".repeat(WakeRequest::MAX_TOKEN_BYTES),
    };
    let reply = store.apply(rotated, &mut local)?;
    assert_eq!(reply.expires_unix, Some(deadline));
    store.invalidate(1)?;
    assert_eq!(store.revision()?, Some(2));
    store.invalidate(2)?;
    store.invalidate(2)?;
    let reopened = Store::open(root.path(), binding(), consent())?;
    let inactive = reopened.apply(WakeRequest::Inspect, &mut local)?;
    assert!(inactive.revision == 3 && inactive.expires_unix.is_none());
    assert!(reopened.apply(register(2), &mut local).is_err());
    reopened.apply(register(3), &mut local)?;
    {
        let mut slot = reopened.lock()?;
        let expiry = slot.state.inspect().expires_unix.ok_or_else(unavailable)?;
        assert!(!slot.state.expire(expiry - 1)?);
        assert!(slot.state.expire(expiry)?);
        slot.publish(&mut local)?;
    }
    assert_eq!(store.revision()?, None);
    assert!(store.apply(register(4), &mut local).is_err());
    Ok(())
}

#[test]
fn dispatch_checks_authority_twice_and_never_replays_even_after_restart() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    let registration = store.apply(register(0), &mut local)?;
    let first = Some(ContentDigest::of(b"first delta"));
    let later = Some(ContentDigest::of(b"later delta"));
    let calls = Cell::new(0);
    let handoffs = Cell::new(0);
    let mut gate = |action: &mut dyn FnMut() -> Result<(), PortError>| {
        calls.set(calls.get() + 1);
        action()
    };
    let handoff = |token: &str, expiry| {
        assert!(token == TOKEN);
        assert_eq!(Some(expiry), registration.expires_unix);
        assert_eq!(calls.get(), 2);
        assert!(matches!(store.invalidate(1), Err(PortError::Busy(_))));
        handoffs.set(handoffs.get() + 1);
        Ok(())
    };
    store.dispatch(0, first, &mut gate, handoff)?;
    store.dispatch(1, None, &mut gate, handoff)?;
    assert_eq!(calls.get(), 0);
    store.dispatch(1, first, &mut gate, handoff)?;
    let next = Store::open(root.path(), binding(), consent())?;
    next.dispatch(1, first, &mut gate, handoff)?;
    next.dispatch(1, later, &mut gate, handoff)?;
    assert_eq!(calls.get(), 2);
    assert_eq!(handoffs.get(), 1);
    // Move the attempt outside the rate window without a wall-clock sleep.
    {
        let mut slot = next.lock()?;
        slot.state.last_attempt = Some(now() - MIN_INTERVAL_SECS);
        slot.publish(&mut local)?;
    }
    let checks = Cell::new(0);
    let result = next.dispatch(
        1,
        later,
        &mut |action| {
            checks.set(checks.get() + 1);
            if checks.get() == 1 {
                action()
            } else {
                Err(PortError::Revoked)
            }
        },
        handoff,
    );
    assert!(matches!(result, Err(PortError::Revoked)));
    assert_eq!(checks.get(), 2);
    assert_eq!(next.revision()?, Some(1));
    {
        let mut slot = next.lock()?;
        slot.state.last_attempt = Some(now() - MIN_INTERVAL_SECS);
        slot.publish(&mut local)?;
    }
    let again = Store::open(root.path(), binding(), consent())?;
    again.dispatch(1, later, &mut gate, handoff)?;
    again.dispatch(1, first, &mut gate, handoff)?;
    assert_eq!(calls.get(), 2);
    assert_eq!(handoffs.get(), 1);
    Ok(())
}

#[test]
fn ciphertext_replay_after_tombstone_and_missing_key_fail_closed() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    store.apply(register(0), &mut local)?;
    let old = fs::read(root.path().join("registration.1"))?;
    assert!(
        !old.windows(TOKEN.len())
            .any(|part| part == TOKEN.as_bytes())
    );
    for file in fs::read_dir(root.path())? {
        assert_eq!(file?.metadata()?.permissions().mode() & 0o777, 0o600);
    }
    store.apply(withdraw(1), &mut local)?;
    assert!(!root.path().join("registration.1").exists());
    fs::write(root.path().join("registration.0"), old)?;
    assert!(store.revision().is_err());
    assert!(Store::open(root.path(), binding(), consent()).is_err());
    fs::remove_file(root.path().join("active.key"))?;
    assert!(Store::open(root.path(), binding(), consent()).is_err());
    Ok(())
}

#[test]
fn interrupted_staging_does_not_authorize_a_registration() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    let staged = root.path().join("staged.key");
    let paused = root.path().join("interrupted");
    // Recreate a stop between syncing both files and running the rename.
    let interrupted = store.apply(register(0), &mut |_| {
        fs::rename(&staged, &paused).map_err(|_| unavailable())?;
        Err(PortError::Revoked)
    });
    assert!(interrupted.is_err());
    fs::rename(paused, staged)?;
    let recovered = Store::open(root.path(), binding(), consent())?;
    assert_eq!(recovered.revision()?, None);
    assert!(!root.path().join("staged.key").exists());
    assert!(!root.path().join("registration.1").exists());
    assert_eq!(recovered.apply(register(0), &mut local)?.revision, 1);
    Ok(())
}

#[test]
fn in_place_change_during_final_recheck_prevents_the_handoff() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    store.apply(register(0), &mut local)?;
    let released = Cell::new(false);
    let mut checks = 0;
    let result = store.dispatch(
        1,
        Some(ContentDigest::of(b"delta")),
        &mut |action| {
            checks += 1;
            if checks == 2 {
                fs::write(root.path().join("active.key"), b"truncated")
                    .map_err(|_| unavailable())?;
            }
            action()
        },
        |_, _| {
            released.set(true);
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(checks, 2);
    assert!(!released.get());
    Ok(())
}

#[test]
fn private_physical_storage_is_pinned_through_the_commit() -> Test {
    let root = private_dir()?;
    let real = root.path().join("real");
    let path = real.join("registration");
    fs::create_dir_all(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
    assert!(Store::open(&path, binding(), consent()).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    symlink(&real, root.path().join("alias"))?;
    assert!(
        Store::open(
            &root.path().join("alias/registration"),
            binding(),
            consent()
        )
        .is_err()
    );
    let store = Store::open(&path, binding(), consent())?;
    let alias = real.join("key-alias");
    fs::hard_link(path.join("active.key"), &alias)?;
    assert!(store.revision().is_err());
    fs::remove_file(alias)?;
    let moved = root.path().join("moved");
    assert!(
        store
            .apply(register(0), &mut |action| {
                fs::rename(&path, &moved).map_err(|_| unavailable())?;
                fs::create_dir(&path).map_err(|_| unavailable())?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                    .map_err(|_| unavailable())?;
                action()
            })
            .is_err()
    );
    assert!(store.revision().is_err());
    assert_eq!(fs::read_dir(&path)?.count(), 0);
    assert_eq!(Store::open(&moved, binding(), consent())?.revision()?, None);
    Ok(())
}

/// Move the end of the stored lease without a wall-clock sleep.
fn set_end(store: &Store, end: i64) -> Result<(), PortError> {
    let mut slot = store.lock()?;
    let active = slot.state.registration.as_mut().ok_or_else(unavailable)?;
    active.expires_unix = end;
    slot.publish(&mut local)
}

#[test]
fn a_standing_consent_outlives_a_restart_but_no_other_enrollment() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    let first = store.apply(standing(binding(), 0), &mut local)?;
    assert!(
        first
            .expires_unix
            .is_some_and(|end| end <= now() + MAX_WAKE_TTL_SECS)
    );
    let event = Some(ContentDigest::of(b"before the restart"));
    store.dispatch(1, event, &mut local, |_, _| Ok(()))?;

    let next_start = ContentDigest::of(b"the next host epoch");
    let restarted = Store::open(root.path(), next_start, consent())?;
    let current = restarted.current()?.ok_or("standing registration")?;
    assert!(current.revision == 2 && current.standing && current.deliverable);
    assert!(matches!(store.revision(), Err(PortError::Revoked)));
    {
        let slot = restarted.lock()?;
        assert!(slot.state.last_event == event && slot.state.last_attempt.is_some());
    }
    // The claim of the earlier start still prevents a replay.
    restarted.dispatch(2, event, &mut local, |_, _| Err(PortError::Revoked))?;
    // The phone sees that its consent is held, and registers for this start.
    let seen = restarted.apply(WakeRequest::InspectStanding, &mut local)?;
    assert!(seen.authority == next_start.to_string() && seen.expires_unix.is_some());
    let renewed = restarted.apply(standing(next_start, 2), &mut local)?;
    assert!(renewed.revision == 3 && renewed.expires_unix == seen.expires_unix);

    let foreign = ContentDigest::of(b"a reissued membership");
    let other = Store::open(root.path(), binding(), foreign)?;
    let reply = other.apply(WakeRequest::InspectStanding, &mut local)?;
    assert!(reply.revision == 4 && reply.expires_unix.is_none());
    Ok(())
}

#[test]
fn time_only_pauses_a_standing_consent_until_a_live_renewal() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    store.apply(standing(binding(), 0), &mut local)?;
    let event = Some(ContentDigest::of(b"after days without a gateway"));
    set_end(&store, now() - 7 * MAX_WAKE_TTL_SECS)?;
    let store = Store::open(root.path(), ContentDigest::of(b"later start"), consent())?;
    assert_eq!(store.revision()?, Some(2));
    let refused = store.dispatch(2, event, &mut local, |_, _| Ok(()));
    assert!(matches!(refused, Err(PortError::Denied(_))));
    // Neither a refusing nor a skipping gate renews anything.
    let refused = store.renew(2, &mut |_| Err(PortError::Revoked));
    assert!(matches!(refused, Err(PortError::Revoked)));
    assert!(store.renew(2, &mut |_| Ok(())).is_err());
    assert!(store.dispatch(2, event, &mut local, |_, _| Ok(())).is_err());
    let gates = Cell::new(0);
    let mut gate = |action: &mut dyn FnMut() -> Result<(), PortError>| {
        gates.set(gates.get() + 1);
        action()
    };
    store.renew(1, &mut gate)?;
    assert_eq!(gates.get(), 0);
    store.renew(2, &mut gate)?;
    store.renew(2, &mut gate)?;
    assert_eq!(gates.get(), 1);
    assert_eq!(store.revision()?, Some(2));
    // The refused attempts have claimed nothing.
    let sent = Cell::new(false);
    store.dispatch(2, event, &mut local, |_, end| {
        sent.set(end > now());
        Ok(())
    })?;
    assert!(sent.get());
    Ok(())
}

#[test]
fn an_inspection_renews_with_its_one_commit_and_a_write_never_does() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    store.apply(standing(binding(), 0), &mut local)?;
    let due = now() + 600;
    set_end(&store, due)?;
    let kept = store.apply(standing(binding(), 1), &mut local)?;
    assert!(kept.revision == 2 && kept.expires_unix == Some(due));
    for query in [WakeRequest::InspectStanding, WakeRequest::Inspect] {
        set_end(&store, due)?;
        let mut commits = 0;
        let reply = store.apply(query, &mut |action| {
            commits += 1;
            action()
        })?;
        assert_eq!(commits, 1);
        assert_eq!(reply.revision, 2);
        assert!(reply.expires_unix.is_some_and(|end| end > due));
    }
    // A consent with an end is never extended.
    store.apply(register(2), &mut local)?;
    set_end(&store, due)?;
    let reply = store.apply(WakeRequest::InspectStanding, &mut local)?;
    assert_eq!(reply.expires_unix, Some(due));
    store.renew(3, &mut |_| Err(PortError::Revoked))?;
    // It also ends with the start of the gateway again.
    let restarted = Store::open(root.path(), ContentDigest::of(b"next start"), consent())?;
    assert_eq!(restarted.revision()?, None);
    Ok(())
}

#[test]
fn a_rejected_token_is_removed_without_ending_a_standing_consent() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding(), consent())?;
    store.apply(standing(binding(), 0), &mut local)?;
    store.reject_token(0)?;
    assert!(store.current()?.is_some_and(|slot| slot.deliverable));
    store.reject_token(1)?;
    let current = store.current()?.ok_or("kept consent")?;
    assert!(current.revision == 2 && current.standing && !current.deliverable);
    let event = Some(ContentDigest::of(b"no token"));
    store.dispatch(2, event, &mut |_| Err(PortError::Revoked), |_, _| {
        Err(PortError::Revoked)
    })?;
    let reopened = Store::open(root.path(), binding(), consent())?;
    let seen = reopened.apply(WakeRequest::InspectStanding, &mut local)?;
    assert!(seen.revision == 2 && seen.expires_unix.is_some());
    reopened.apply(standing(binding(), 2), &mut local)?;
    assert!(reopened.current()?.is_some_and(|slot| slot.deliverable));

    // Withdrawal, the full end and a consent with an end leave nothing.
    let ended = reopened.apply(withdraw(3), &mut local)?;
    assert!(ended.revision == 4 && ended.expires_unix.is_none());
    reopened.apply(register(4), &mut local)?;
    reopened.reject_token(5)?;
    assert!(reopened.current()?.is_none());
    reopened.apply(standing(binding(), 6), &mut local)?;
    reopened.invalidate(7)?;
    assert!(reopened.current()?.is_none());
    reopened.apply(standing(binding(), 8), &mut local)?;
    Store::forget(root.path())?;
    Store::forget(root.path())?;
    assert!(reopened.current()?.is_none());
    Ok(())
}

#[test]
fn stored_states_of_a_24_hour_consent_keep_their_shape() -> Test {
    let authority = binding().to_string();
    let old = format!(
        r#"{{"authority":"{authority}","revision":1,"registration":{{"token":"{TOKEN}","expires_unix":600}},"last_event":null,"last_attempt":null,"previous":[]}}"#
    );
    let state: State = serde_json::from_str(&old)?;
    let registration = state.registration.as_ref().ok_or("registration")?;
    assert!(registration.token.is_some() && registration.standing.is_none());
    assert!(registration.ended(600) && !registration.ended(599));
    assert_eq!(serde_json::to_string(&state)?, old);
    Ok(())
}
