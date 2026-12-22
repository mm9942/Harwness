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

fn withdraw(revision: u64) -> WakeRequest {
    WakeRequest::Withdraw {
        expected_authority: binding().to_string(),
        expected_revision: revision,
    }
}

#[test]
fn inspection_and_every_write_require_an_actual_live_commit() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding())?;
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
    let restarted = Store::open(root.path(), binding())?;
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
    let old = Store::open(root.path(), binding())?;
    old.apply(register(0), &mut local)?;
    let new_binding = ContentDigest::of(b"another membership epoch");
    let current = Store::open(root.path(), new_binding)?;
    let reply = current.apply(WakeRequest::Inspect, &mut local)?;
    assert_eq!(reply.authority, new_binding.to_string());
    assert!(reply.revision == 2 && reply.expires_unix.is_none());
    assert!(current.apply(register(2), &mut local).is_err());
    assert!(matches!(old.revision(), Err(PortError::Revoked)));
    assert!(old.apply(register(1), &mut local).is_err());
    let original = Store::open(root.path(), binding())?;
    assert_eq!(original.revision()?, None);
    assert!(original.apply(register(1), &mut local).is_err());
    Ok(())
}

#[test]
fn rotation_keeps_the_lease_and_only_exact_invalidations_take_effect() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding())?;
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
    let reopened = Store::open(root.path(), binding())?;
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
    let store = Store::open(root.path(), binding())?;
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
    let next = Store::open(root.path(), binding())?;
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
    let again = Store::open(root.path(), binding())?;
    again.dispatch(1, later, &mut gate, handoff)?;
    again.dispatch(1, first, &mut gate, handoff)?;
    assert_eq!(calls.get(), 2);
    assert_eq!(handoffs.get(), 1);
    Ok(())
}

#[test]
fn ciphertext_replay_after_tombstone_and_missing_key_fail_closed() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding())?;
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
    assert!(Store::open(root.path(), binding()).is_err());
    fs::remove_file(root.path().join("active.key"))?;
    assert!(Store::open(root.path(), binding()).is_err());
    Ok(())
}

#[test]
fn interrupted_staging_does_not_authorize_a_registration() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding())?;
    let staged = root.path().join("staged.key");
    let paused = root.path().join("interrupted");
    // Recreate a stop between syncing both files and running the rename.
    let interrupted = store.apply(register(0), &mut |_| {
        fs::rename(&staged, &paused).map_err(|_| unavailable())?;
        Err(PortError::Revoked)
    });
    assert!(interrupted.is_err());
    fs::rename(paused, staged)?;
    let recovered = Store::open(root.path(), binding())?;
    assert_eq!(recovered.revision()?, None);
    assert!(!root.path().join("staged.key").exists());
    assert!(!root.path().join("registration.1").exists());
    assert_eq!(recovered.apply(register(0), &mut local)?.revision, 1);
    Ok(())
}

#[test]
fn in_place_change_during_final_recheck_prevents_the_handoff() -> Test {
    let root = private_dir()?;
    let store = Store::open(root.path(), binding())?;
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
    assert!(Store::open(&path, binding()).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    symlink(&real, root.path().join("alias"))?;
    assert!(Store::open(&root.path().join("alias/registration"), binding()).is_err());
    let store = Store::open(&path, binding())?;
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
    assert_eq!(Store::open(&moved, binding())?.revision()?, None);
    Ok(())
}
