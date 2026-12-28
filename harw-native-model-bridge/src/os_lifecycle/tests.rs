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
