//! Use the managed dispatch path, real temporary stores and the fixture provider.
//! The provider counts the call and loses its response before a receipt is saved.

use super::*;
use crate::journal::{Journal, Mutation, Status};
use harw_job_store::StoreRecord;
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};

fn provision(path: &std::path::Path) -> LocalHpkeDekWrapper {
    let wrapper = LocalHpkeDekWrapper::new(
        "fixture/recovery",
        1,
        CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    )
    .unwrap();
    Journal::provision_fixture(path, &wrapper).unwrap();
    wrapper
}

fn run(
    host: &mut Fixture,
    store: &FsJobRecordStore,
    journal: &Journal<'_>,
) -> Result<Status, Error> {
    let claim = host.claim.clone();
    dispatch::run_one(host, store, journal, &Peer, &Permit, &claim)
}

fn lost_receipt(damage_all: bool) {
    let (jobs, store, mut original) = fixture_runner();
    let private = tempfile::tempdir().unwrap();
    let root = private.path().join("v3");
    let wrapper = provision(&root);
    let journal = Journal::open(&root, &wrapper).unwrap();
    original.fault = 14; // The fixture loses the result after invocation.
    assert!(matches!(
        run(&mut original, &store, &journal),
        Ok(Status::AckUnknown)
    ));
    assert_eq!(
        (
            original.reservations,
            original.calls.get(),
            original.commits
        ),
        (1, 1, 0)
    );
    let rows = journal.records().list_all(|_| true).unwrap();
    assert_eq!(rows.len(), 3);
    let records = root.join("records");
    for row in &rows {
        let id = row.record_id();
        std::fs::write(records.join(format!(".{id}.interrupted.tmp")), b"{").unwrap();
        if damage_all {
            std::fs::write(records.join(format!("{id}.json")), b"{").unwrap();
        }
    }
    assert_eq!(journal.records().remove_orphaned_temps().unwrap(), 3);
    if damage_all {
        assert!(journal.records().list_all(|_| true).unwrap().is_empty());
        for row in &rows {
            let id = row.record_id();
            assert!(!records.join(format!("{id}.json")).exists());
            assert!(std::fs::read_dir(&records).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{id}.json.corrupt-"))
            }));
        }
    }
    drop(rows);
    drop(journal);
    drop(store);

    let store = FsJobRecordStore::create_ambient(jobs.path()).unwrap();
    let journal = Journal::open(&root, &wrapper).unwrap();
    assert!(matches!(
        journal.recover(&mut original, &store, &Peer, &Permit),
        Err(Error::Unsupported)
    ));
    let admission = original.a.clone();
    let claim = original.claim.clone();
    let pin = dispatch::Assignment {
        admission: &admission,
        claim: &claim,
    };
    let prior = journal.recover_for(&mut original, &store, &Peer, &Permit, &pin);
    if damage_all {
        assert!(matches!(prior, Err(Error::Unknown)));
    } else {
        assert!(matches!(prior, Ok(Status::AckUnknown)));
    }
    let expired = store
        .reconcile_expired(original.claim.lease.expires_at, 1, None)
        .unwrap();
    let [(id, _, recovered)] = expired.expired.as_slice() else {
        panic!("one expired job should be scheduled for retry");
    };
    assert_eq!(id, &original.claim.job.id);
    let mut replacement = worker(
        store
            .claim_job(
                id,
                &RunnerId::new("worker").unwrap(),
                ClaimTerms {
                    now: recovered.retry_scheduled_for.unwrap(),
                    lease_ttl: SignedDuration::from_secs(60),
                },
            )
            .unwrap(),
    );
    replacement.fault = 14;
    replacement.calls = Rc::clone(&original.calls);
    assert!(replacement.claim.token.epoch > original.claim.token.epoch);
    assert_eq!(
        replacement.a.request.operation_id,
        original.a.request.operation_id
    );
    assert_eq!(replacement.a.request.budget_reservation.attempt, 2);
    assert!(matches!(
        preflight(&mut original, &store, &Peer, &Permit),
        Err(Error::Stale)
    ));
    // This claim is authorized. A stale-claim failure would mask the missing fence.
    assert!(preflight(&mut replacement, &store, &Peer, &Permit).is_ok());
    assert_eq!(
        journal.record(&mut replacement, &store, &Peer, &Permit, Mutation::Reserve),
        Err(Error::Conflict)
    );
    assert!(matches!(
        run(&mut replacement, &store, &journal),
        Ok(Status::AckUnknown)
    ));
    assert_eq!(
        (
            replacement.reservations,
            replacement.calls.get(),
            replacement.commits
        ),
        (0, 1, 0)
    );
}

#[test]
fn lost_receipt_cannot_dispatch_again_after_cleanup_restart_and_reclaim() {
    lost_receipt(false);
}

#[test]
fn quarantine_of_all_three_rows_cannot_release_an_already_used_operation() {
    lost_receipt(true);
}

#[test]
fn quarantined_allocation_cannot_fund_another_operation() {
    let (_jobs, store, mut original) = fixture_runner();
    let private = tempfile::tempdir().unwrap();
    let root = private.path().join("v3");
    let wrapper = provision(&root);
    {
        let journal = Journal::open(&root, &wrapper).unwrap();
        original.fault = 10;
        assert!(matches!(
            run(&mut original, &store, &journal),
            Ok(Status::Settled { .. })
        ));
        assert_eq!(
            (
                original.reservations,
                original.calls.get(),
                original.commits
            ),
            (1, 1, 1)
        );
        let allocation = format!(
            "allocation-{:016x}.json",
            original.a.request.budget_reservation.id
        );
        let path = root.join("records").join(allocation);
        assert!(path.is_file());
        std::fs::write(&path, b"{").unwrap();
        assert_eq!(journal.records().list_all(|_| true).unwrap().len(), 2);
        assert!(!path.exists());
    }
    let journal = Journal::open(&root, &wrapper).unwrap();
    let mut other = worker(original.claim.clone());
    other.calls = Rc::clone(&original.calls);
    other.fault = 10;
    other.a.request.operation_id = 2;
    other.a.request.budget_reservation.operation_id = 2;
    assert!(preflight(&mut other, &store, &Peer, &Permit).is_ok());
    assert!(matches!(
        run(&mut other, &store, &journal),
        Ok(Status::AckUnknown)
    ));
    assert_eq!(
        (other.reservations, other.calls.get(), other.commits),
        (0, 1, 0)
    );

    // The failed attempt consumed operation 2. A fresh operation and a fresh
    // allocation can still run, so unrelated quarantine did not block the store.
    other.a.request.operation_id = 3;
    other.a.request.budget_reservation.operation_id = 3;
    other.a.request.budget_reservation.id = 2;
    assert!(matches!(
        run(&mut other, &store, &journal),
        Ok(Status::Settled { .. })
    ));
    assert_eq!(
        (other.reservations, other.calls.get(), other.commits),
        (1, 2, 1)
    );
}
