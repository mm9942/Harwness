//! Owner-backed implementation of the existing bridge. The provider has
//! no access to the SQL transaction or to checkpoint advancement.
use super::*;
pub use harw_app_adapter::private_job::JobRef;
pub use harw_app_adapter_host::{Admission, Cost, Principal, VerifiedOutput};
use harw_app_adapter_host::Authority;

/// Implemented by the retained gateway checkpoint. There is no in-memory
/// default, SQL-derived floor or provisioning path in the runner.
pub trait Custody {
    /// Optional local inspection of the durable assignment before reserving.
    /// The ordinary owner has no series access. The enrolled owner may run
    /// one scoped read here. No provider permit exists at this boundary.
    fn assigned<N: Native>(&self, _owner: &mut Managed<'_, '_, N, Self>) -> Result<(), Error>
    where Self: Sized { Ok(()) }

    fn head(&self, domain: Domain) -> Result<Head, Error>;
    fn advance_book(
        &self, ledger: &Ledger<'_>, db: &mut OwnerConnection, assignment: &Assignment<'_>,
        write: Write<'_>, current: impl FnMut() -> Result<u64, Error>,
    ) -> Result<Head, Error>;
}

/// A one-use witness constructed only after the Managed runner read back
/// a durable reservation. It cannot be manufactured from caller input.
pub struct ReservedInvocation<'a,'s> {
    assignment: &'a Assignment<'s>,
    unused: std::sync::atomic::AtomicBool,
}

impl ReservedInvocation<'_, '_> {
    pub(crate) fn consume(&self, assignment:&Assignment<'_>) -> bool {
        std::ptr::eq(self.assignment, assignment)
            && self.unused.swap(false,std::sync::atomic::Ordering::SeqCst)
    }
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
        &mut self, assignment: &Assignment<'_>, permit:&ReservedInvocation<'_,'_>,
    ) -> Result<(VerifiedOutput, Opened), Error>;
}

enum Phase {
    Fresh,
    Assigned,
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

impl<N: Native, C: super::series::SeriesCustody> Managed<'_, '_, N, C> {
    /// The host holds its approval guard through this call. Reuse the
    /// admitted assignment, live authority, checkpoint and book connection.
    /// A hint borrows the transaction. Only confirm_series_reviewed consumes
    /// it for publication, after settlement and before one-shot reopen.
    pub fn with_series<T>(
        &mut self, key: &dyn DekWrapper,
        operation: impl FnOnce(
            Transaction<'_>, &Stage<'_>, &crate::Vault<'_>, &crate::series::SeriesLease<'_>,
        ) -> harw_translation_memory::Result<T>,
    ) -> harw_translation_memory::Result<T> {
        use harw_translation_memory::{Error as MemoryError, native::{SeriesPartition, SeriesSelection}};
        if !matches!(self.phase, Phase::Assigned | Phase::Reserved(_) | Phase::Settled)
            || !self.db.is_autocommit()
        {
            return Err(MemoryError::Denied);
        }
        let tx = self.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| MemoryError::Custody)?;
        let owner = super::series::Authenticated {
            native: &*self.native, custody: self.custody, ledger: self.ledger,
            assignment: &self.assignment, settled: matches!(self.phase, Phase::Settled),
        };
        let stage = self.assignment.stage;
        let record = owner.live(stage)?;
        let approved = record.access;
        let vault = crate::Vault {
            key, partition: record.partition, head: record.memory_head, scope: &record.source,
        };
        let lease = crate::series::SeriesLease {
            owner: &owner, approved, journal: SeriesPartition {
                selection: SeriesSelection {
                    instance: approved.instance, project: approved.project, series: approved.series,
                },
                partition: record.partition, scope: &record.source,
            },
        };
        operation(tx, stage, &vault, &lease)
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
        self.phase = Phase::Assigned;
        let custody = self.custody;
        let inspected = custody.assigned(self);
        self.phase = Phase::Uncertain;
        inspected?;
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
        let permit=ReservedInvocation {assignment:task,unused:std::sync::atomic::AtomicBool::new(true)};
        let (output, value) = match self.native.invoke_once(task,&permit) {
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
pub(crate) use tests::series_native;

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

    pub(crate) fn series_native(approved: &Admission) -> impl Native + '_ {
        Fixture { approved, calls: 0, lost: false }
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
        fn invoke_once(&mut self, task: &Assignment<'_>, permit:&ReservedInvocation<'_,'_>) -> Result<(VerifiedOutput, Opened), Error> {
            assert!(permit.consume(task));
            assert!(!permit.consume(task));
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
    fn exact_http_translation_uses_one_reviewed_model_and_measured_candidate() -> Result<(),Error> {
        exercise_http_candidate(0)
    }

    #[test]
    fn exact_http_candidate_denies_unknown_charge_and_revoked_or_mismatched_settlement() -> Result<(),Error> {
        for case in 1..=5 { exercise_http_candidate(case)?; }
        Ok(())
    }

    #[test]
    fn native_route_reaches_durable_page_readback_and_holds_unknown_cost() -> Result<(), Error> {
        exercise_http_candidate(6)?;
        exercise_http_candidate(7)
    }

    struct OwnerProof<'a> {
        admission: &'a Admission,
        stamps: crate::translation::route::RouteStamps,
        tariff: [u8;32],
    }

    impl crate::translation::native::Owner for OwnerProof<'_> {
        type Caller = u64;
        type Grant = u64;
        fn now(&self) -> u64 { 2 }
        fn bind(&mut self, caller: &u64) -> Result<(Principal, JobRef, Cost), Error> {
            if *caller != 42 { return Err(Error::Denied); }
            Ok((self.admission.principal.clone(), self.admission.request.job_ref, self.admission.ceiling))
        }
        fn authorize(&mut self, caller: &u64, grant: &u64, task: &Assignment<'_>) -> Result<Admission, Error> {
            if *caller != 42 || *grant != 17 { return Err(Error::Denied); }
            self.current(task)?;
            Ok(self.admission.clone())
        }
        fn current(&self, task: &Assignment<'_>) -> Result<u64, Error> {
            if task.stage.admission != self.admission || task.account != self.stamps.account
                || task.route != self.stamps.route || task.model != self.stamps.model || task.binding != [1;32]
            { return Err(Error::Denied); }
            Ok(2)
        }
        fn fence(&self, task: &Assignment<'_>) -> Result<std::sync::Arc<dyn Fn()->bool+Send+Sync>, Error> {
            self.current(task)?;
            Ok(std::sync::Arc::new(||true))
        }
        fn tariff_commitment(&self, task: &Assignment<'_>) -> Result<[u8;32], Error> { self.current(task)?; Ok(self.tariff) }
        fn input_bound(&self, request: &harw_core::ModelRequest) -> Option<u64> {
            assert!(request.tools.is_empty());
            Some(40)
        }

    }

    fn exercise_http_candidate(case: u8) -> Result<(),Error> {
        use crate::{page::{LivePage,ReviewedPage}, translation::route::{self,ExactRoute}};
        use harw_app_adapter::{Dialect,SourceRef,Snapshot,TextSlot};
        use harw_config::{ResolvedConfig,ProviderToml,ModelToml,app_models::{AppModelBindings,AppModelRole,AppModelSelection}};
        use harw_protocol::app_adapter::page::{PageProjection,source_digest};
        use std::{io::{BufRead,BufReader,Read,Write},net::TcpListener,time::{Duration,Instant},sync::Arc};
        let listener=TcpListener::bind(("127.0.0.1",0)).map_err(|_|Error::Invalid)?;
        listener.set_nonblocking(true).map_err(|_|Error::Invalid)?;
        let port=listener.local_addr().map_err(|_|Error::Invalid)?.port();
        let server=std::thread::spawn(move || -> Result<serde_json::Value,Error> {
            let end=Instant::now()+Duration::from_secs(8);
            let mut socket=loop {
                match listener.accept() {
                    Ok((socket,_))=>break socket,
                    Err(e) if e.kind()==std::io::ErrorKind::WouldBlock && Instant::now()<end =>
                        std::thread::sleep(Duration::from_millis(10)),
                    Err(_)=>return Err(Error::Unknown),
                }
            };
            socket.set_read_timeout(Some(Duration::from_secs(5))).map_err(|_|Error::Invalid)?;
            socket.set_write_timeout(Some(Duration::from_secs(5))).map_err(|_|Error::Invalid)?;
            let mut reader=BufReader::new(&mut socket);
            let mut length=None;
            let mut bytes=0;
            loop {
                let mut line=String::new();
                let n=reader.read_line(&mut line).map_err(|_|Error::Invalid)?;
                bytes+=n;
                if n==0 || bytes>16384 {return Err(Error::Invalid);}
                if line=="\r\n" {break;}
                if let Some((name,value))=line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {length=value.trim().parse::<usize>().ok();}
                    assert!(!name.eq_ignore_ascii_case("authorization"));
                }
            }
            let length=length.filter(|n|*n<=32768).ok_or(Error::Invalid)?;
            let mut data=vec![0;length];
            reader.read_exact(&mut data).map_err(|_|Error::Invalid)?;
            let request=serde_json::from_slice(&data).map_err(|_|Error::Invalid)?;
            let body=serde_json::json!({"id":"fixture","object":"chat.completion","created":0,
                "model":"offline-test","choices":[{"index":0,"message":{"role":"assistant",
                    "content":r#"{"values":["Hallo"]}"#},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,
                    "prompt_tokens_details":{"cached_tokens":if case==7 {1} else {0}}}}).to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body)
                .map_err(|_|Error::Invalid)?;
            Ok(request)
        });
        let mut config=ResolvedConfig::default();
        let provider:ProviderToml=serde_json::from_value(serde_json::json!({
            "name":"fixture","api":"openai-chat","base_url":format!("http://127.0.0.1:{port}/v1"),
            "models":["offline-test"],"stream":false,"retry_timeouts":false
        })).map_err(|_|Error::Invalid)?;
        let model:ModelToml=serde_json::from_value(serde_json::json!({"id":"offline-test","provider":"fixture"}))
            .map_err(|_|Error::Invalid)?;
        config.providers.insert("fixture".into(),provider);
        config.models.insert("offline-test".into(),model);
        let mut bindings=AppModelBindings::default();
        bindings.set(AppModelRole::Translation,AppModelSelection::Exact {
            provider:"fixture".into(),model:"offline-test".into(),
        });
        let route=ExactRoute::resolve(&config,&bindings,[3;32],None).map_err(|_|Error::Denied)?;
        let changed=ExactRoute::resolve(&config,&bindings,[4;32],None).map_err(|_|Error::Denied)?;
        assert!(route.stamps.resolution!=changed.stamps.resolution);
        let (mut admission,mut plan,scope)=inputs();
        admission.request.budget_reservation.resolution=route.stamps.resolution;
        plan.role_resolutions.insert(harw_app_adapter::private_job::Role::Translate,route.stamps.resolution);
        plan.permissions=harw_app_adapter::private_job::Access::AuthorizedSnapshot;
        let r=&admission.request;
        let snap=Snapshot{source:SourceRef{dialect:Dialect::Browser,document:9,revision:4},
            slots:vec![TextSlot{id:11,text:"Hello".into()}]};
        let projection=PageProjection{document:9,revision:4,slot_ids:vec![11],
            originals:source_digest(9,4,[(11,"Hello")]).ok_or(Error::Invalid)?,
            manifest:r.job_ref.manifest,source_hash:r.piece_ref.source_hash,
            protected_group:r.piece_ref.protected_group_digest,input:r.input_digest,
            projection:admission.projection,route:route.stamps.resolution};
        let reviewed=ReviewedPage::capture(&snap,&admission,&projection).map_err(|_|Error::Invalid)?;
        let live=LivePage{snapshot:&snap,projection:&projection,reader:None};
        let mut stage=fixture(&admission,&plan,&scope,false);
        stage.page=Some(&reviewed);
        let approved=stage.review_commitment().map_err(|_|Error::Invalid)?;
        let claim=fresh_claim()?;
        let mut task=assignment(&stage,&claim);
        task.account=route.stamps.account;
        task.route=route.stamps.route;
        task.model=route.stamps.model;
        // Test-only witness: the production constructor is Managed::invoke_once,
        // whose separate durable ledger tests verify the reservation phase.
        let permit=ReservedInvocation{assignment:&task,unused:std::sync::atomic::AtomicBool::new(true)};
        let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_|Error::Invalid)?;
        let home=tempfile::tempdir().map_err(|_|Error::Invalid)?;
        if case >= 6 {
            use crate::translation::native::{Invocation, RouteNative};
            let key = LocalHpkeDekWrapper::new("fixture/native-route", 1, CryptoPolicy::strongest(),
                secrecy::SecretBox::new(vec![7;32].into_boxed_slice())).map_err(|_|Error::Invalid)?;
            let book = ledger(&key);
            let mut db = OwnerConnection::open(home.path().join("owner.db")).map_err(|_|Error::Invalid)?;
            db.execute_batch("PRAGMA synchronous=FULL").map_err(|_|Error::Invalid)?;
            let tx = db.transaction().map_err(|_|Error::Invalid)?;
            let head = book.provision(&tx, task.buckets().into_iter().map(|bucket|Limit {
                bucket,tokens:100,micros:40,admissions:2,
            }).collect(), ||Ok(()))?;
            tx.commit().map_err(|_|Error::Unknown)?;
            let floor = Floor(Cell::new(head));
            use crate::translation::tariff::{Terms,ReviewedTariff};
            let terms=Terms { stamps:route.stamps,source:[83;32],revision:1,valid_from:1,valid_until:100,
                input_per_mtok_micros:100_000,output_per_mtok_micros:100_000,
                cache_read_per_mtok_micros:None,cache_write_per_mtok_micros:None,reasoning_in_output:false };
            let tariff=ReviewedTariff::open(terms,terms.commitment()?)?;
            let mut proof = OwnerProof { admission:&admission,stamps:route.stamps,tariff:tariff.commitment() };
            if case==6 {
                let mut stale_config=config.clone();
                stale_config.providers.get_mut("fixture").ok_or(Error::Invalid)?.base_url="http://127.0.0.1:1/v1".into();
                let invocation = Invocation { runtime:&rt,live:&live,approved,route:&route,config:&stale_config,
                    bindings:&bindings,home:home.path(),resolver:None,account_scope:None,
                    output_tokens:8,batch_id:10,tariff:&tariff,stop:harw_types::cancel::CancelToken::new() };
                let mut stale=RouteNative::new(&mut proof,invocation);
                for caller in [41,42] {
                    let mut a=assignment(&stage,&claim);
                    a.account=route.stamps.account;a.route=route.stamps.route;a.model=route.stamps.model;
                    let mut managed=Managed::new(&mut stale,&floor,&book,&mut db,a);
                    assert!(matches!(stage.execute_managed(&claim,&mut managed,&caller,&17,|_|Ok(claim.lease.expires_at)),Dispatch::Refused));
                    assert!(floor.0.get()==head);
                }
            }
            if case==6 {
                proof.tariff=[99;32];
                let request = Invocation { runtime:&rt,live:&live,approved,route:&route,config:&config,
                    bindings:&bindings,home:home.path(),resolver:None,account_scope:None,
                    output_tokens:8,batch_id:10,tariff:&tariff,stop:harw_types::cancel::CancelToken::new() };
                let mut stale=RouteNative::new(&mut proof,request);
                let mut a=assignment(&stage,&claim);
                a.account=route.stamps.account;a.route=route.stamps.route;a.model=route.stamps.model;
                let mut managed=Managed::new(&mut stale,&floor,&book,&mut db,a);
                assert!(matches!(stage.execute_managed(&claim,&mut managed,&42,&17,|_|Ok(claim.lease.expires_at)),Dispatch::Refused));
                assert!(floor.0.get()==head);
                drop(managed);drop(stale);
                proof.tariff=tariff.commitment();
            }
            let invocation = Invocation { runtime:&rt,live:&live,approved,route:&route,config:&config,
                bindings:&bindings,home:home.path(),resolver:None,account_scope:None,
                output_tokens:8,batch_id:10,tariff:&tariff,stop:harw_types::cancel::CancelToken::new() };
            let mut native=RouteNative::new(&mut proof,invocation);
            for i in 0..2 {
                let mut a=assignment(&stage,&claim);
                a.account=route.stamps.account;a.route=route.stamps.route;a.model=route.stamps.model;
                let mut managed=Managed::new(&mut native,&floor,&book,&mut db,a);
                let outcome=stage.execute_managed(&claim,&mut managed,&42,&17,|_|Ok(claim.lease.expires_at));
                if case==6 && i==0 {
                    let Dispatch::Committed(commit)=outcome else {panic!("expected a durable page commit")};
                    let reopened=managed.reopen()?;
                    assert!(reopened.row.output.actual==Cost{tokens:5,micros:1});
                    assert_eq!(commit.batch(),10);
                    reopened.deliver(*commit,&stage,&claim,[1;32],[2;32],|delivery,domain,head| {
                        assert!(domain==book.domain && head==floor.0.get());
                        assert!(matches!(delivery.payload,crate::delivery::Payload::Page(page) if page.batch.slots[0].text=="Hallo" && page.tokens==5));
                        Ok(())
                    })?;
                    assert!(managed.reopen().is_err());
                } else {
                    assert!(matches!(outcome,Dispatch::Reconcile));
                    assert!(managed.reopen().is_err());
                }
            }
            drop(native);
            let tx=db.transaction().map_err(|_|Error::Invalid)?;
            let stored=book.load(&tx,floor.0.get())?;
            let expected=if case==6 {(95,39,1)}else{(36,30,1)};
            assert!(stored.balances.iter().all(|b|(b.tokens,b.micros,b.admissions)==expected));
            let request=server.join().map_err(|_|Error::Unknown)??;
            assert_eq!(request["model"],"offline-test");
            assert!(request["messages"].to_string().contains("Hello"));
            return Ok(());
        }
        let current:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(||true);
        let candidate=rt.block_on(route::invoke(&task,&permit,&live,approved,&route,&config,&bindings,
            home.path(),None,None,8,|request| {
                assert!(request.tools.is_empty());
                assert_eq!(request.max_output_tokens,Some(8));
                Some(40)
            },current.clone(),||2,harw_types::cancel::CancelToken::new())).map_err(|_|Error::Unknown)?;
        assert_eq!(candidate.batch().slots[0].id,11);
        assert_eq!(candidate.batch().slots[0].text,"Hallo");
        assert_eq!(candidate.usage().total(),5);
        let expected = candidate.batch().digest().ok_or(Error::Invalid)?;
        let current_settlement = Cell::new(true);
        let mut other = assignment(&stage, &claim);
        other.account = route.stamps.account;
        other.route = route.stamps.route;
        other.model = route.stamps.model;
        other.binding = [99; 32];
        let candidate_assignment = if case == 5 { &other } else { &task };
        let outcome = candidate.verify_for_settlement(candidate_assignment,
            if case == 4 { 0 } else { 10 }, || current_settlement.get(), || 2,
            |stamps, usage| {
                assert_eq!(stamps.resolution, route.stamps.resolution);
                assert_eq!(usage.total(), 5);
                match case {
                    1 => None,
                    2 => Some(admission.ceiling.micros.saturating_add(1)),
                    3 => { current_settlement.set(false); Some(1) },
                    4 | 5 => panic!("stale candidate must not request charge"),
                    _ => Some(1),
                }
            });
        match case {
            0 => {
                let (output, value) = outcome?;
                assert_eq!(output.digest, expected);
                assert_eq!(output.actual.tokens, 5);
                assert_eq!(output.actual.micros, 1);
                assert!(matches!(value, Opened::Page(b) if b.digest()==Some(expected)));
            }
            1 => assert!(matches!(outcome, Err(Error::Unknown))),
            2 => assert!(matches!(outcome, Err(Error::Busy))),
            3 => assert!(matches!(outcome, Err(Error::Revoked))),
            4 | 5 => assert!(matches!(outcome, Err(Error::Stale))),
            _ => panic!("unexpected case"),
        }
        assert!(rt.block_on(route::invoke(&task,&permit,&live,approved,&route,&config,&bindings,
            home.path(),None,None,8,|_|Some(40),current,||2,harw_types::cancel::CancelToken::new())).is_err());
        let request=server.join().map_err(|_|Error::Unknown)??;
        assert_eq!(request["model"],"offline-test");
        assert!(request["tools"].is_null() || request["tools"]==serde_json::json!([]));
        assert!(request["messages"].to_string().contains("Hello"));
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
