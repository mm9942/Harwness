//! The job and journal are real temporary stores. Only the provider is fake.
//! A process can disappear after a send and before writing a receipt.

use super::*;
use crate::journal::{Journal, Mutation, Status};
use harw_job_store::StoreRecord;
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};

fn send_without_receipt(
    journal: &Journal<'_>,
    host: &mut Fixture,
    store: &FsJobRecordStore,
    calls: &Cell<u32>,
) -> Result<(), Error> {
    journal.record(host, store, &Peer, &Permit, Mutation::Reserve)?;
    calls.set(calls.get() + 1);
    // Neither settlement nor an explicit AckUnknown reaches the journal.
    Ok(())
}

fn lost_receipt(damage_both: bool) {
    let jobs = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let wrapper = LocalHpkeDekWrapper::new(
        "fixture/recovery",
        1,
        CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    )
    .unwrap();
    let store = FsJobRecordStore::create_ambient(jobs.path()).unwrap();
    let mut original = claimed_worker(&store);
    let journal = Journal::open(private.path(), &wrapper).unwrap();
    let calls = Cell::new(0);
    send_without_receipt(&journal, &mut original, &store, &calls).unwrap();
    assert_eq!(calls.get(), 1);
    let rows = journal.records().list_all(|_| true).unwrap();
    assert_eq!(rows.len(), 2);
    let records = private.path().join("records");
    for row in &rows {
        let id = row.record_id();
        std::fs::write(records.join(format!(".{id}.interrupted.tmp")), b"{").unwrap();
        if damage_both {
            std::fs::write(records.join(format!("{id}.json")), b"{").unwrap();
        }
    }
    assert_eq!(journal.records().remove_orphaned_temps().unwrap(), 2);
    if damage_both {
        // Listing must move both corrupt rows aside under their record locks.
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
    let journal = Journal::open(private.path(), &wrapper).unwrap();
    let prior = journal.recover(&mut original, &store, &Peer, &Permit);
    if damage_both {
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
    // A real, current replacement claim reaches the journal. A stale
    // authority failure here would hide a missing reservation fence.
    assert!(preflight(&mut replacement, &store, &Peer, &Permit).is_ok());
    assert!(matches!(
        journal.recover(&mut replacement, &store, &Peer, &Permit),
        Err(Error::Unknown)
    ));
    let again = send_without_receipt(&journal, &mut replacement, &store, &calls);
    assert_eq!(calls.get(), 1);
    assert_eq!(again, Err(Error::Conflict));
}

#[test]
fn lost_receipt_cannot_dispatch_again_after_cleanup_restart_and_reclaim() {
    lost_receipt(false);
}

#[test]
fn quarantine_of_both_rows_cannot_release_an_already_used_operation() {
    lost_receipt(true);
}
