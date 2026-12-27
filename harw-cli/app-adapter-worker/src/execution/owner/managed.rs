//! Owner-backed implementation of the existing bridge. The provider has
//! no access to the SQL transaction or to checkpoint advancement.
use super::*;
pub use harw_app_adapter::private_job::JobRef;
pub use harw_app_adapter_host::{Admission, Cost, Principal, VerifiedOutput};
use harw_app_adapter_host::Authority;

/// Implemented by the retained gateway checkpoint. There is no in-memory
/// default, SQL-derived floor or provisioning path in the runner.
pub trait Custody {
    fn head(&self, domain: Domain) -> Result<Head, Error>;
    fn advance_book(
        &self, ledger: &Ledger<'_>, db: &mut OwnerConnection, assignment: &Assignment<'_>,
        write: Write<'_>, current: impl FnMut() -> Result<u64, Error>,
    ) -> Result<Head, Error>;
}

/// Native authentication and invocation only. Every check must bind the
/// exact immutable assignment (including account, route and model) and
/// authenticated owner. An invocation must never retry, switch or fall back.
pub trait Native {
    type Caller;
    type Grant;
    fn now(&self) -> u64;
    fn bind(&mut self, caller: &Self::Caller) -> Result<(Principal, JobRef, Cost), Error>;
    fn authorize(
        &mut self, caller: &Self::Caller, grant: &Self::Grant, assignment: &Assignment<'_>,
    ) -> Result<Admission, Error>;
    /// Nonblocking guard on the live grant. No host, job or SQL re-entry.
    fn current(&self, assignment: &Assignment<'_>) -> Result<u64, Error>;
    fn invoke_once(
        &mut self, assignment: &Assignment<'_>,
    ) -> Result<(VerifiedOutput, Opened), Error>;
}

enum Phase {
    Fresh,
    Reserved(u64),
    Returned(u64, Opened),
    Settled,
    Uncertain,
}

pub struct Managed<'a, 's, N, C> {
    native: &'a mut N,
    custody: &'a C,
    ledger: &'a Ledger<'a>,
    db: &'a mut OwnerConnection,
    assignment: Assignment<'s>,
    phase: Phase,
}

impl<'a, 's, N: Native, C: Custody> Managed<'a, 's, N, C> {
    /// Only for the owner of an already admitted private claim.
    pub fn new(
        native: &'a mut N, custody: &'a C, ledger: &'a Ledger<'a>,
        db: &'a mut OwnerConnection, assignment: Assignment<'s>,
    ) -> Self {
        Self { native, custody, ledger, db, assignment, phase: Phase::Fresh }
    }

    fn write(&mut self, change: Write<'_>) -> Result<u64, Error> {
        let native = &*self.native;
        let a = &self.assignment;
        let next = self.custody.advance_book(self.ledger, self.db, a, change, || native.current(a))?;
        Ok(next.revision)
    }

    /// No data from the provider is published directly.
    pub fn reopen(&mut self) -> Result<Reopened, Error> {
        if !matches!(self.phase, Phase::Settled) { return Err(Error::Stale); }
        self.phase = Phase::Uncertain;
        let a = &self.assignment;
        self.ledger.reopen(self.db, a, |domain| self.custody.head(domain), || self.native.current(a))
    }
}

impl<N: Native, C: Custody> Authority for Managed<'_, '_, N, C> {
    type Caller = N::Caller;
    type Grant = N::Grant;

    fn now(&self) -> u64 { self.native.now() }

    fn bind(&mut self, caller: &Self::Caller) -> Result<(Principal, JobRef, Cost), Error> {
        self.native.bind(caller)
    }

    fn authorize(&mut self, caller: &Self::Caller, grant: &Self::Grant) -> Result<Admission, Error> {
        let admission = self.native.authorize(caller, grant, &self.assignment)?;
        if &admission != self.assignment.stage.admission { return Err(Error::Denied); }
        Ok(admission)
    }

    fn reserve(&mut self, a: &Admission) -> Result<(), Error> {
        if !matches!(self.phase, Phase::Fresh) || a != self.assignment.stage.admission {
            return Err(Error::Conflict);
        }
        self.phase = Phase::Uncertain;
        let assigned = self.write(Write::Assign)?;
        let held = self.write(Write::Change {
            allocation_revision: assigned, change: Change::Reserve,
        })?;
        // Complete the blocking read before the bridge's final live
        // membership, deadline and lease check, never after it.
        let task = &self.assignment;
        let snapshot = self.ledger.readback(self.db, task, |d| self.custody.head(d),
            || self.native.current(task))?;
        if snapshot.revision != held || !matches!(snapshot.allocation, Allocation::Reserved) {
            return Err(Error::Stale);
        }
        self.phase = Phase::Reserved(held);
        Ok(())
    }

    fn invoke_once(&mut self, a: &Admission) -> Result<VerifiedOutput, Error> {
        let Phase::Reserved(held) = std::mem::replace(&mut self.phase, Phase::Uncertain)
            else { return Err(Error::Conflict); };
        let task = &self.assignment;
        if a != task.stage.admission { return Err(Error::Denied); }
        let opened = self.native.now();
        let now = self.native.current(task)?;
        if !task.stage.owner_window(opened).contains(&now) { return Err(Error::Stale); }
        task.stage.check_translation(now).map_err(|_| Error::Revoked)?;
        let (output, value) = match self.native.invoke_once(task) {
            Ok(result) => result,
            Err(_) => {
                // A lost response must retain the entire charge. A failed
                // Unknown transition also leaves the reservation fenced.
                let _ = self.write(Write::Change {
                    allocation_revision: held, change: Change::Unknown,
                });
                return Err(Error::Unknown);
            }
        };
        self.phase = Phase::Returned(held, value);
        Ok(output)
    }

    fn settle(&mut self, a: &Admission, receipt: &PieceReceipt, output: &VerifiedOutput)
        -> Result<(), Error>
    {
        let Phase::Returned(held, value) = std::mem::replace(&mut self.phase, Phase::Uncertain)
            else { return Err(Error::Conflict); };
        if a != self.assignment.stage.admission { return Err(Error::Denied); }
        self.write(Write::Change {
            allocation_revision: held, change: Change::Settle(receipt, output, value),
        })?;
        self.phase = Phase::Settled;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{assignment, fresh_claim, ledger};
    use crate::execution::settlement::Dispatch;
    use crate::review::tests::{fixture, inputs};
    use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
    use std::cell::Cell;

    struct Floor(Cell<Head>);

    impl Custody for Floor {
        fn head(&self, _: Domain) -> Result<Head, Error> { Ok(self.0.get()) }

        fn advance_book(
            &self, book: &Ledger<'_>, db: &mut OwnerConnection, task: &Assignment<'_>,
            write: Write<'_>, current: impl FnMut() -> Result<u64, Error>,
        ) -> Result<Head, Error> {
            let prior = self.0.get();
            let next = book.commit(db, prior, task, write, current)?.successor(book.domain, prior)?;
            self.0.set(next);
            Ok(next)
        }
    }

    struct Fixture<'a> {
        approved: &'a Admission,
        calls: usize,
        lost: bool,
    }

    impl Native for Fixture<'_> {
        type Caller = ();
        type Grant = ();
        fn now(&self) -> u64 { 2 }
        fn bind(&mut self, _: &()) -> Result<(Principal, JobRef, Cost), Error> {
            let a = self.approved;
            Ok((a.principal.clone(), a.request.job_ref, a.ceiling))
        }
        fn authorize(&mut self, _: &(), _: &(), _: &Assignment<'_>) -> Result<Admission, Error> {
            Ok(self.approved.clone())
        }
        fn current(&self, _: &Assignment<'_>) -> Result<u64, Error> { Ok(self.now()) }
        fn invoke_once(&mut self, task: &Assignment<'_>) -> Result<(VerifiedOutput, Opened), Error> {
            self.calls += 1;
            if self.lost { return Err(Error::Unknown); }
            let r = task.stage.admission.request;
            let text = String::from("local fixture");
            let output = VerifiedOutput {
                digest: *blake3::hash(text.as_bytes()).as_bytes(),
                actual: Cost { tokens: 2, micros: 1 },
                result: StageResult {
                    operation_id: r.operation_id, status: State::Verified,
                    bounded_value: Value::ValidatedBatchRef(10),
                    witnesses: vec![r.piece_ref],
                    actual_resolution_stamp: Some(r.budget_reservation.resolution),
                    usage: Some(2), charge_state: Charge::Reported,
                },
            };
            Ok((output, Opened::Literal(Zeroizing::new(text))))
        }
    }

    fn exercise(lost: bool) -> Result<(), Error> {
        let (admission, plan, scope) = inputs();
        let stage = fixture(&admission, &plan, &scope, false);
        let claim = fresh_claim()?;
        let key = LocalHpkeDekWrapper::new("fixture/owner", 1, CryptoPolicy::strongest(),
            secrecy::SecretBox::new(vec![7; 32].into_boxed_slice())).map_err(|_| Error::Invalid)?;
        let ledger = ledger(&key);
        let root = tempfile::tempdir().map_err(|_| Error::Invalid)?;
        let mut db = OwnerConnection::open(root.path().join("owner.db")).map_err(|_| Error::Invalid)?;
        db.execute_batch("PRAGMA synchronous=FULL").map_err(|_| Error::Invalid)?;
        let limits = assignment(&stage, &claim).buckets().into_iter().map(|bucket| Limit {
            bucket, tokens: 100, micros: 40, admissions: 2,
        }).collect();
        let tx = db.transaction().map_err(|_| Error::Invalid)?;
        let head = ledger.provision(&tx, limits, || Ok(()))?;
        tx.commit().map_err(|_| Error::Unknown)?;
        let floor = Floor(Cell::new(head));
        let mut provider = Fixture { approved: &admission, calls: 0, lost };
        for attempt in 0..2 {
            let mut owner = Managed::new(&mut provider, &floor, &ledger, &mut db, assignment(&stage, &claim));
            let result = stage.execute_managed(&claim, &mut owner, &(), &(), |_| {
                Ok(claim.lease.expires_at)
            });
            if lost || attempt != 0 {
                assert!(matches!(result, Dispatch::Reconcile));
                assert!(owner.reopen().is_err());
            } else {
                assert!(matches!(result, Dispatch::Committed(_)));
                owner.reopen()?;
                assert!(owner.reopen().is_err());
            }
        }
        assert_eq!(provider.calls, 1);
        let tx = db.transaction().map_err(|_| Error::Invalid)?;
        let book = ledger.load(&tx, floor.0.get())?;
        let expected = if lost { (36, 30, 1) } else { (98, 39, 1) };
        assert!(book.balances.iter().all(|b| (b.tokens, b.micros, b.admissions) == expected));
        let row = book.position(&assignment(&stage, &claim))?;
        assert!(matches!(&book.rows[row].state, Status::Unknown) == lost);
        Ok(())
    }

    #[test]
    fn managed_settlement_reopens_once_without_reinvocation() -> Result<(), Error> {
        exercise(false)
    }

    #[test]
    fn managed_lost_reply_retains_all_five_holds() -> Result<(), Error> {
        exercise(true)
    }
}
