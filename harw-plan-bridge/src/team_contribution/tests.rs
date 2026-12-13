use std::cell::Cell;

use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey, CoordinatorRef};
use harw_types::{NodeId, TenantId};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Authority {
    current: TeamPeer,
    other: TeamPeer,
    owner: bool,
    peer: bool,
    now: Timestamp,
}

impl Clock for Authority {
    fn now(&self) -> Timestamp {
        self.now
    }
}

impl TeamAuthority for Authority {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if !self.owner || grant.issuer != self.current || grant.recipient != self.other {
            return Err(TeamError::Denied);
        }
        operation(self)
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if !self.peer || request.issuer != self.current || request.recipient != self.other {
            return Err(TeamError::Denied);
        }
        operation(self)
    }
}

#[derive(Default)]
struct Evidence(Cell<u32>);

impl ApprovedArtifactReader for Evidence {
    fn verify(&self, evidence: &ApprovedArtifact) -> TeamResult<ArtifactRead> {
        self.0.set(self.0.get() + 1);
        Ok(ArtifactRead {
            digest: evidence.digest,
            bytes: 3,
        })
    }
}

fn fixture() -> TestResult<(Authority, PeerReadGrant, ContributionRequest)> {
    let owner = AssistantScope {
        issuer: NodeId::try_from_str("owner-authority")?,
        issuer_key_fingerprint: [1; 32],
        tenant: TenantId::from_str("tenant"),
        user_id: "operator".into(),
    };
    let coordinator = CoordinatorRef {
        node: NodeId::try_from_str("coordinator")?,
        key_fingerprint: [2; 32],
        epoch: NonZeroU64::MIN,
    };
    let peer = |name: &str| -> TestResult<TeamPeer> {
        Ok(TeamPeer {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: owner.clone(),
                    instance_id: AssistantInstanceId::try_from(name.to_owned())?,
                },
                coordinator: coordinator.clone(),
            },
            config_revision: NonZeroU64::MIN,
        })
    };
    let scope = PeerReadGrant {
        team_id: "review".into(),
        project: "release-project".into(),
        plan_id: PlanId::parse("release")?,
        plan_revision: RevisionId::new(4),
        step: TaskId::new("verify-evidence"),
        contribution_revision: NonZeroU64::MIN,
        occurrence: NonZeroU64::MIN,
        issuer: peer("issuer")?,
        recipient: peer("recipient")?,
        artifact: ApprovedArtifact {
            digest: ContentDigest::of(b"one"),
            max_bytes: NonZeroU32::new(8).ok_or("test limit")?,
        },
        revision: NonZeroU64::MIN,
        expires_at: Timestamp::from_second(100)?,
        team_bytes: NonZeroU64::new(10).ok_or("test budget")?,
        revoked: false,
    };
    let authority = Authority {
        current: scope.issuer.clone(),
        other: scope.recipient.clone(),
        owner: true,
        peer: true,
        now: Timestamp::UNIX_EPOCH,
    };
    let request = ContributionRequest {
        team_id: scope.team_id.clone(),
        project: scope.project.clone(),
        plan_id: scope.plan_id.clone(),
        plan_revision: scope.plan_revision,
        step: scope.step.clone(),
        contribution_revision: scope.contribution_revision,
        occurrence: scope.occurrence,
        issuer: scope.issuer.clone(),
        recipient: scope.recipient.clone(),
        grant_revision: scope.revision,
        artifact: scope.artifact,
    };
    Ok((authority, scope, request))
}

#[test]
fn exact_grant_and_receipt_survive_restart_without_redispatch_or_budget_reset() -> TestResult {
    let (authority, mut grant, mut request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    let evidence = Evidence::default();
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Denied)
    ));
    store.replace_grant(&authority, None, &grant)?;
    assert!(store.receipt(&authority, &request)?.is_none());
    let first = store.execute(&authority, &evidence, &request)?;
    assert!(matches!(first.status, ContributionStatus::Verified { .. }));
    assert_eq!(evidence.0.get(), 1);
    drop(store);
    let store = TeamContributionStore::open(directory.path())?;
    assert_eq!(
        store.execute(&authority, &evidence, &request)?.intent,
        first.intent
    );
    assert_eq!(evidence.0.get(), 1);
    let mut altered = request.clone();
    altered.artifact.max_bytes = NonZeroU32::new(7).ok_or("test limit")?;
    assert!(matches!(
        store.execute(&authority, &evidence, &altered),
        Err(TeamError::Conflict)
    ));
    grant.occurrence = NonZeroU64::new(2).ok_or("test occurrence")?;
    store.replace_grant(&authority, None, &grant)?;
    assert_eq!(
        store
            .receipt(&authority, &request)?
            .ok_or("missing receipt")?
            .intent,
        first.intent
    );
    request.occurrence = grant.occurrence;
    request.grant_revision = grant.revision;
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Budget)
    ));
    assert_eq!(evidence.0.get(), 1);
    Ok(())
}

#[test]
fn owner_only_grants_exclude_self_wrong_scope_stale_instance_and_revoked_dispatch() -> TestResult {
    let (mut authority, mut grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    let evidence = Evidence::default();
    authority.owner = false;
    assert!(matches!(
        store.replace_grant(&authority, None, &grant),
        Err(TeamError::Denied)
    ));
    authority.owner = true;
    let mut self_grant = grant.clone();
    self_grant.recipient = grant.issuer.clone();
    assert!(matches!(
        store.replace_grant(&authority, None, &self_grant),
        Err(TeamError::Denied)
    ));
    let mut foreign = grant.clone();
    foreign.recipient.instance.key.scope.tenant = TenantId::from_str("foreign");
    assert!(matches!(
        store.replace_grant(&authority, None, &foreign),
        Err(TeamError::Denied)
    ));
    store.replace_grant(&authority, None, &grant)?;
    let mut next = request.clone();
    next.recipient.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("test epoch")?;
    assert!(matches!(
        store.execute(&authority, &evidence, &next),
        Err(TeamError::Denied)
    ));
    next = request.clone();
    next.step = TaskId::new("another-step");
    assert!(matches!(
        store.execute(&authority, &evidence, &next),
        Err(TeamError::Denied)
    ));
    authority.now = grant.expires_at;
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Denied)
    ));
    authority.now = Timestamp::UNIX_EPOCH;
    grant.revoked = true;
    grant.revision = NonZeroU64::new(2).ok_or("test revision")?;
    store.replace_grant(&authority, Some(NonZeroU64::MIN), &grant)?;
    next = request;
    next.grant_revision = grant.revision;
    assert!(matches!(
        store.execute(&authority, &evidence, &next),
        Err(TeamError::Denied)
    ));
    assert_eq!(evidence.0.get(), 0);
    Ok(())
}

#[test]
fn an_uncertain_durable_read_never_reinvokes_the_reader() -> TestResult {
    let (authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
    let pending = ContributionReceipt {
        request: request.clone(),
        intent: intent_commitment(&request)?,
        reserved_bytes: request.artifact.max_bytes,
        status: ContributionStatus::Pending,
    };
    {
        let _lock = store.store.lock(&selector)?;
        let mut ledger = store.read_ledger(&selector)?.ok_or("missing ledger")?;
        ledger.entries.push(pending);
        store.write_ledger(&selector, &ledger)?;
    }
    drop(store);
    let store = TeamContributionStore::open(directory.path())?;
    let evidence = Evidence::default();
    let observed = store
        .receipt(&authority, &request)?
        .ok_or("missing pending receipt")?;
    assert!(matches!(observed.status, ContributionStatus::Pending));
    assert!(matches!(
        store.execute(&authority, &evidence, &request)?.status,
        ContributionStatus::Pending
    ));
    assert_eq!(evidence.0.get(), 0);
    Ok(())
}

#[test]
fn receipt_observes_pending_through_writer_lock_without_renewal_or_dispatch() -> TestResult {
    let (mut authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
    let _writer = store.store.lock(&selector)?;
    let mut ledger = store.read_ledger(&selector)?.ok_or("missing ledger")?;
    ledger.entries.push(ContributionReceipt {
        request: request.clone(),
        intent: intent_commitment(&request)?,
        reserved_bytes: request.artifact.max_bytes,
        status: ContributionStatus::Pending,
    });
    store.write_ledger(&selector, &ledger)?;
    let observer = TeamContributionStore::open_existing(directory.path())?;
    let pending = observer
        .receipt(&authority, &request)?
        .ok_or("pending receipt")?;
    assert!(matches!(pending.status, ContributionStatus::Pending));
    authority.now = grant.expires_at;
    assert!(matches!(
        observer.receipt(&authority, &request),
        Err(TeamError::Denied)
    ));
    assert!(TeamContributionStore::open_existing(&directory.path().join("absent")).is_err());
    assert!(!directory.path().join("absent").exists());
    Ok(())
}

#[test]
fn a_foreign_or_duplicate_history_entry_invalidates_the_ledger() -> TestResult {
    let (authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let verified = store.execute(&authority, &Evidence::default(), &request)?;
    let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
    let mut ledger = store.read_ledger(&selector)?.ok_or("missing ledger")?;
    ledger.entries.push(verified.clone());
    store.write_ledger(&selector, &ledger)?;
    assert!(matches!(
        store.receipt(&authority, &request),
        Err(TeamError::InvalidLedger)
    ));
    ledger.entries.pop();
    let mut foreign = verified;
    foreign.request.occurrence = NonZeroU64::new(2).ok_or("next occurrence")?;
    foreign.request.project = "other-project".into();
    foreign.intent = intent_commitment(&foreign.request)?;
    ledger.entries.push(foreign);
    store.write_ledger(&selector, &ledger)?;
    assert!(matches!(
        store.receipt(&authority, &request),
        Err(TeamError::InvalidLedger)
    ));
    Ok(())
}
