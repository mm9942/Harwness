//! Synthetic records only. No executable, provider or Linux probe is launched.
use super::*;
use harw_job_runtime::{Budget, HostFacts, HostLandlock, Job, JobScopeId, Lease, RetryPolicy};
use harw_native_model::Cancellation;
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use std::{num::NonZeroUsize, sync::Mutex, time::Duration};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn facts() -> HostFacts {
    HostFacts {
        target_os: "linux".into(),
        landlock: HostLandlock { lsm_active: Some(true), abi: Some(5) },
        bwrap_available: true,
        cgroup_v2_delegated: true,
        user_namespaces: Some(true),
        ..HostFacts::default()
    }
}

fn profile(facts: HostFacts) -> Result<LinuxProfile, Error> {
    LinuxProfile::check(&HostReport::from_facts(facts), BackendKind::BwrapTrampoline, true)
}

#[test]
fn incomplete_host_is_refused_by_dimension() {
    let mut host = facts();
    host.target_os = "other".into();
    assert_eq!(profile(host).err(), Some(Error::LinuxRequired));
    let mut host = facts();
    host.user_namespaces = None;
    assert_eq!(profile(host).err(), Some(Error::Missing("user_namespaces")));
    let mut host = facts();
    host.landlock.abi = Some(4);
    assert_eq!(profile(host).err(), Some(Error::Missing("filesystem")));
    let mut pinned = facts();
    pinned.bwrap_available = false;
    assert!(profile(pinned).is_ok());
    let host = HostReport::from_facts(facts());
    assert_eq!(LinuxProfile::check(&host, BackendKind::None, true).err(),
               Some(Error::Missing("bwrap")));
    assert!(LinuxProfile::check(&host, BackendKind::BwrapTrampoline, false).is_err());
}

fn package() -> Package<'static> {
    Package {
        pin: PackagePin {
            weights: ContentDigest::of(b"toy"),
            interface: ContentDigest::of(b"byte"),
        },
        weights: b"toy",
        interface: b"byte",
    }
}

struct Toy;
impl Engine for Toy {
    type Request = Box<dyn FnOnce() -> u8 + Send>;
    type Response = u8;

    fn infer(&self, request: Self::Request, _: &Cancellation) -> Result<u8, ModelError> {
        Ok(request())
    }
}

struct Fixture {
    registry: NamespaceRegistry,
    parent: RuntimeNamespace,
    live: Mutex<LiveAttempt>,
    drained: Mutex<Option<(WorkId, u64, ContentDigest)>>,
    scope: ContentDigest,
}

impl Owner for Fixture {
    fn namespaces(&self) -> &NamespaceRegistry {
        &self.registry
    }

    fn current(&self, _: &WorkId) -> Option<LiveAttempt> {
        Some(self.live.lock().ok()?.clone())
    }

    fn drained(&self, work: &WorkId, epoch: u64, proof: ContentDigest) -> bool {
        self.drained.lock().is_ok_and(|drained| {
            drained.as_ref() == Some(&(work.clone(), epoch, proof))
        })
    }
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let registry = NamespaceRegistry::new(NonZeroUsize::new(2).ok_or("capacity")?);
        let scope_id = JobScopeId::new("synthetic")?;
        let parent = registry.register_root(scope_id.clone(), NamespaceSegment::new("worker")?)?;
        let scope = ContentDigest::of(b"synthetic-scope");
        let now = SystemClock.now();
        let ttl = Duration::from_secs(60).try_into()?;
        let mut job = Job::new(WorkId::new(), JobKind::Worker, Budget::unbounded(),
                               RetryPolicy::try_new(1, ttl, 1.0, ttl)?, now);
        job.mark_ready(now)?;
        let lease = Lease::acquire_fenced(job.id.clone(), "fixture", now, ttl, 1, "first")?;
        job.state = JobState::Running;
        let record = StoredJob {
            job,
            scope: JobScope::new(TenantId::from_str("test"), WorkspaceId::from_str("ws"),
                                 ApprovalActor::Operator { id: "synthetic".into() }),
            input: Default::default(),
            submitted_at: now,
            not_before: now,
            lease: Some(lease),
            lease_epoch: 1,
            completion: None,
            cancellation: None,
            revision: 1,
            trace: None,
        };
        let live = LiveAttempt {
            profile: profile(facts())?,
            record,
            spec: JobSpec::command("fixture").scope(scope_id)
                .sandbox(SandboxProfileName::NoNetwork)
                .resources(harw_job_runtime::ResourceRequest {
                    memory_max: Some(64 * 1024 * 1024),
                    pids_max: Some(4),
                    wall_timeout: Some(ttl),
                    ..Default::default()
                })
                .sandbox_requirement(SandboxRequirement::Required).build()?,
            parent: parent.clone(),
            scope_pin: scope,
            package: package().pin,
            sandbox: SandboxReport::uniform(EnforcementState::Enforced),
            os_namespace: EnforcementState::Enforced,
            cgroup: EnforcementState::Enforced,
        };
        Ok(Self { registry, parent, live: Mutex::new(live), drained: Mutex::new(None), scope })
    }

    fn state(&self) -> TestResult<std::sync::MutexGuard<'_, LiveAttempt>> {
        self.live.lock().map_err(|_| "fixture lock".into())
    }

    fn claim(&self) -> TestResult<JobClaim> {
        let guard = self.state()?;
        let record = &guard.record;
        let lease = record.lease.clone().ok_or("missing lease")?;
        Ok(JobClaim { job: record.job.clone(), scope: record.scope.clone(),
                      token: lease.token(), lease })
    }

    fn start(&self, claim: &JobClaim) -> Result<NativeUnit<'_, Toy>, Error> {
        NativeUnit::start(self, &self.parent, claim, self.scope, package(), |_| Ok(Toy))
    }
}

#[test]
fn restart_requires_a_fresh_attempt_and_fences_old_handles() -> TestResult {
    let f = Fixture::new()?;
    let claim = f.claim()?;
    let mut unit = f.start(&claim)?;
    let old = unit.id().clone();
    let namespace = unit.namespace().clone();
    assert_eq!(unit.infer(&old, Box::new(|| 7))?, 7);
    assert_eq!(unit.restart(&claim, package(), |_| Ok(Toy)), Err(Error::Model(ModelError::Busy)));
    unit.stop(&old)?;
    assert_eq!(unit.status(), Status::Stopped);
    assert_eq!(unit.restart(&claim, package(), |_| Ok(Toy)), Err(Error::StaleClaim));
    {
        let mut live = f.state()?;
        live.record.lease_epoch = 2;
        live.record.lease = Some(Lease::acquire_fenced(claim.job.id.clone(), "fixture", SystemClock.now(),
                                                       claim.lease.ttl, 2, "second")?);
    }
    assert_eq!(unit.restart(&f.claim()?, package(), |_| Ok(Toy)), Err(Error::StillDraining));
    *f.drained.lock().map_err(|_| "drain lock")? =
        Some((claim.job.id, claim.token.epoch, claim.token.endpoint_commitment()));
    unit.restart(&f.claim()?, package(), |_| Ok(Toy))?;
    assert_ne!(&old, unit.id());
    assert_eq!(namespace.path(), unit.namespace().path());
    assert!(namespace.generation() < unit.namespace().generation());
    assert!(!f.registry.is_current(&namespace)?);
    assert_eq!(unit.stop(&old), Err(Error::StaleInstance));
    assert_eq!(unit.infer(&old, Box::new(|| 9)), Err(Error::StaleInstance));
    assert_eq!(unit.infer(unit.id(), Box::new(|| 8))?, 8);
    Ok(())
}

#[test]
fn preflight_cannot_replace_observed_enforcement_or_owner_scope() -> TestResult {
    let f = Fixture::new()?;
    let claim = f.claim()?;
    f.state()?.sandbox.network = EnforcementState::Partial;
    assert_eq!(f.start(&claim).err(), Some(Error::Missing("network")));
    f.state()?.sandbox.network = EnforcementState::Enforced;
    f.state()?.scope_pin = ContentDigest::of(b"foreign");
    assert_eq!(f.start(&claim).err(), Some(Error::WrongScope));
    Ok(())
}

#[test]
fn loss_of_isolation_at_factory_boundaries_blocks_load_or_publication() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Revoking<'a> {
        fixture: &'a Fixture,
        reads: AtomicUsize,
        revoke_at: usize,
    }

    impl Owner for Revoking<'_> {
        fn namespaces(&self) -> &NamespaceRegistry {
            self.fixture.namespaces()
        }

        fn current(&self, work: &WorkId) -> Option<LiveAttempt> {
            let mut live = self.fixture.current(work)?;
            // A transient loss must be observed even if a later read
            // would report enforced isolation again.
            if self.reads.fetch_add(1, Ordering::SeqCst) + 1 == self.revoke_at {
                live.sandbox.network = EnforcementState::Partial;
            }
            Some(live)
        }

        fn drained(&self, work: &WorkId, epoch: u64, proof: ContentDigest) -> bool {
            self.fixture.drained(work, epoch, proof)
        }
    }

    for (revoke_at, expected_calls) in [(1, 0), (2, 0), (3, 1), (4, 1)] {
        let fixture = Fixture::new()?;
        let claim = fixture.claim()?;
        let owner = Revoking { fixture: &fixture, reads: AtomicUsize::new(0), revoke_at };
        let mut calls = 0;
        let result = NativeUnit::start(
            &owner, &fixture.parent, &claim, fixture.scope, package(), |_| {
                calls += 1;
                Ok(Toy)
            },
        );
        assert_eq!(result.err(), Some(Error::Missing("network")));
        assert_eq!(calls, expected_calls);
        assert_eq!(owner.reads.load(Ordering::SeqCst), revoke_at);
        // A refused start must not leave the private slot occupied.
        let retry = fixture.start(&claim)?;
        retry.stop(retry.id())?;
    }
    Ok(())
}

#[test]
fn losing_the_lease_during_load_releases_the_leaf() -> TestResult {
    let f = Fixture::new()?;
    let claim = f.claim()?;
    let result = NativeUnit::start(&f, &f.parent, &claim, f.scope, package(), |_| {
        f.live.lock().map_err(|_| ModelError::Unavailable)?.record.lease_epoch = 2;
        Ok(Toy)
    });
    assert_eq!(result.err(), Some(Error::StaleClaim));
    f.state()?.record.lease_epoch = 1;
    let unit = f.start(&claim)?;
    assert!(unit.namespace().generation().get() > 1);
    let _draining = f.registry.retire_subtree(&f.parent)?;
    assert_eq!(unit.infer(unit.id(), Box::new(|| 1)), Err(Error::StaleInstance));
    unit.stop(unit.id())?;
    Ok(())
}

#[test]
fn revoked_during_inference_discards_the_result_and_allows_stop() -> TestResult {
    let fixture = std::sync::Arc::new(Fixture::new()?);
    let unit = fixture.start(&fixture.claim()?)?;
    let owner = std::sync::Arc::clone(&fixture);
    let result = unit.infer(unit.id(), Box::new(move || {
        if let Ok(mut live) = owner.state() {
            live.record.lease = None;
        }
        99
    }));
    assert_eq!(result, Err(Error::StaleClaim));
    unit.stop(unit.id())?;
    assert_eq!(unit.status(), Status::Stopped);
    Ok(())
}

#[test]
fn enforced_permissive_policy_cannot_satisfy_the_offline_profile() -> TestResult {
    let f = Fixture::new()?;
    let claim = f.claim()?;
    f.state()?.spec.sandbox_profile = SandboxProfileName::WorkspaceBuild;
    assert_eq!(f.start(&claim).err(), Some(Error::Missing("no_network_profile")));
    f.state()?.spec.sandbox_profile = SandboxProfileName::NoNetwork;
    f.state()?.spec.resources.memory_max = None;
    assert_eq!(f.start(&claim).err(), Some(Error::Missing("bounded_resources")));
    Ok(())
}

struct MetadataProbe;
impl Engine for MetadataProbe {
    type Request = crate::NativeRecallMetadata;
    type Response = crate::NativeMemoryAdvice;

    fn infer(&self, input: Self::Request, _: &Cancellation) -> Result<Self::Response, ModelError> {
        Ok(crate::NativeMemoryAdvice::ProposeReview { revision: input.revision })
    }
}

#[test]
fn isolated_review_rejects_foreign_instance_attempt_scope_and_package_before_read() -> TestResult {
    let f = Fixture::new()?;
    let claim = f.claim()?;
    let unit = NativeUnit::start(&f, &f.parent, &claim, f.scope, package(), |_| Ok(MetadataProbe))?;
    let check = |id: &InstanceId, row: &JobClaim, scope, pin| unit.admitted_review(id, row, scope, pin);
    let id = unit.id();
    let pin = package().pin;
    assert_eq!(check(id, &claim, f.scope, pin), Ok(()));
    assert_eq!(check(&InstanceId(WorkId::new()), &claim, f.scope, pin), Err(Error::StaleInstance));
    let mut stale = claim.clone();
    stale.token.epoch += 1;
    assert_eq!(check(id, &stale, f.scope, pin), Err(Error::StaleClaim));
    stale = claim.clone();
    stale.job.attempts += 1;
    assert_eq!(check(id, &stale, f.scope, pin), Err(Error::StaleClaim));
    let other = ContentDigest::of(b"other synthetic scope");
    assert_eq!(check(id, &claim, other, pin), Err(Error::WrongScope));
    for wrong in [PackagePin { interface: other, ..pin }, PackagePin { weights: other, ..pin }] {
        assert_eq!(check(id, &claim, f.scope, wrong), Err(Error::Model(ModelError::PackageMismatch)));
    }
    unit.stop(id)?;
    assert_eq!(check(id, &claim, f.scope, pin), Err(Error::Model(ModelError::NotRunning)));
    Ok(())
}

#[cfg(unix)]
#[test]
fn isolated_fact_review_discards_proof_if_lease_is_lost_during_verification() -> TestResult {
    use harw_memory::{
        Fact, FactScope, FactStore, FactType,
        facts::{FactTerms, Sensitivity},
        project_part::{OriginLabel, ProjectId},
        routing::MemoryStorageScope,
    };
    use crate::{BridgeError, CurrentFactAccess, MemorySpaceRef, MountedFactSource, NativeFactRevalidation};
    let f = Fixture::new()?;
    let claim = f.claim()?;
    let unit = NativeUnit::start(&f, &f.parent, &claim, f.scope, package(), |_| Ok(MetadataProbe))?;
    let dir = tempfile::tempdir()?;
    let source = MemorySpaceRef {
        owner: "fixture", space: "p", storage_node: "node",
        scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
    };
    let store = FactStore::open(dir.path(), FactScope::Project)?
        .with_origin(OriginLabel::Project(ProjectId::parse(&"a".repeat(32)).unwrap()));
    let fact = Fact {
        name: "fixture".into(), description: "fixture".into(), fact_type: FactType::Fact,
        scope: FactScope::Project, created: time::OffsetDateTime::UNIX_EPOCH,
        updated: time::OffsetDateTime::UNIX_EPOCH, confidence: 0.75,
        sources: vec!["synthetic".into()], tags: vec![], body: "synthetic observation".into(),
    };
    store.write_with_terms(&fact, FactTerms { sensitivity: Sensitivity::Normal, valid_until: None })?;
    let mount = MountedFactSource::from_verified_mount(source, &store)?;
    let run = |revoke| unit.review_fact(
        unit.id(), &claim, f.scope, package().pin, &mount, "node", "fixture",
        |s, name| (s == source && name == "fixture").then_some(CurrentFactAccess { processor: None }),
        |metadata| {
            if revoke {
                f.state().unwrap().record.lease = None;
            }
            NativeFactRevalidation::Corroborated {
                revision: metadata.revision, evidence: ContentDigest::of(b"independent fixture"),
            }
        },
    );
    let candidate = run(false).unwrap().unwrap();
    assert!(candidate.observation().matches_source(source, "fixture"));
    assert_eq!(run(true), Err(BridgeError::Host(Error::StaleClaim)));
    Ok(())
}

#[cfg(feature = "session-context")]
#[test]
fn isolated_session_review_denies_revocation_and_same_counts_from_another_revision() -> TestResult {
    use crate::session_context::{ContextAdmission, ContextAdvice, ContextRefusal};
    use harw_context_ledger::{FileLedger, LedgerEntry, LedgerKind, LedgerSink, TurnActivity, MAX_OBSERVED_TURNS};
    use harw_core::session::AgentSession;
    use harw_extension_api::ExtensionRegistryBuilder;
    use harw_types::AgentRole;
    use std::sync::Arc;
    struct CountsProbe;
    impl Engine for CountsProbe {
        type Request = TurnActivity;
        type Response = ContextAdvice;
        fn infer(&self, input: TurnActivity, _: &Cancellation) -> Result<ContextAdvice, ModelError> {
            assert_eq!(input.offered_records, 1);
            Ok(ContextAdvice::ReviewContext)
        }
    }
    let dir = tempfile::tempdir()?;
    let ledger = Arc::new(FileLedger::open(dir.path(), 4096)?);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let mut session = AgentSession::new(
        AgentRole::Assistant, None, ExtensionRegistryBuilder::default().build(), events,
    ).with_context_ledger(Some(ledger.clone()));
    let handle = session.try_start_turn().unwrap();
    let f = Fixture::new()?;
    let claim = f.claim()?;
    let unit = NativeUnit::start(&f, &f.parent, &claim, f.scope, package(), |_| Ok(CountsProbe))?;
    let admission = ContextAdmission::new(f.scope, &session, &handle).unwrap();
    let offered = || LedgerEntry::new(
        session.id().as_str(), handle.turn_id.as_str(), LedgerKind::Offered, "synthetic",
    );
    let run = |current: &mut dyn FnMut(&ContextAdmission) -> bool| unit.review_session(
        unit.id(), &claim, package().pin, &session, &handle, &admission, current,
    );
    assert_eq!(run(&mut |_| true), Ok(None));
    ledger.record(&[offered()]);
    assert_eq!(run(&mut |_| true), Ok(Some(ContextAdvice::ReviewContext)));
    let mut first = true;
    assert_eq!(run(&mut |_| std::mem::take(&mut first)), Err(ContextRefusal::Denied));
    let before = session.native_context_snapshot(&handle).unwrap();
    let mut reads = 0;
    let result = run(&mut |_| {
        reads += 1;
        if reads == 2 {
            for i in 0..MAX_OBSERVED_TURNS {
                ledger.record(&[LedgerEntry::new("other", &format!("t{i}"), LedgerKind::Used, "x")]);
            }
            ledger.record(&[offered()]);
        }
        true
    });
    let after = session.native_context_snapshot(&handle).unwrap();
    assert_eq!(before.0, after.0);
    assert_ne!(before.1, after.1);
    assert_eq!(result, Err(ContextRefusal::Stale));
    Ok(())
}
