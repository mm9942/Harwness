use std::{
    cell::Cell,
    sync::atomic::{AtomicUsize, Ordering},
};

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
    expiry: Option<Expiry>,
}

struct Expiry {
    at: Timestamp,
    fresh_samples: usize,
    samples: AtomicUsize,
}

impl Authority {
    fn expire_after(&mut self, fresh_samples: usize, at: Timestamp) {
        self.expiry = Some(Expiry {
            at,
            fresh_samples,
            samples: AtomicUsize::new(0),
        });
    }
}

impl Clock for Authority {
    fn now(&self) -> Timestamp {
        if let Some(expiry) = &self.expiry
            && expiry.samples.fetch_add(1, Ordering::SeqCst) >= expiry.fresh_samples
        {
            return expiry.at;
        }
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
        work: None,
    };
    let authority = Authority {
        current: scope.issuer.clone(),
        other: scope.recipient.clone(),
        owner: true,
        peer: true,
        now: Timestamp::UNIX_EPOCH,
        expiry: None,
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
        work: None,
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
        reserved_bytes: request.artifact.max_bytes.get(),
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
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::AlreadyStarted)
    ));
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
        reserved_bytes: request.artifact.max_bytes.get(),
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
fn owner_cancellation_survives_restart_without_a_read_or_sibling_budget_charge() -> TestResult {
    let (authority, mut grant, mut request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    request.artifact.max_bytes = NonZeroU32::new(7).ok_or("narrower limit")?;
    let cancelled = store.cancel_before_dispatch(&authority, &grant, &request)?;
    let output = serde_json::to_value(&cancelled)?;
    assert_eq!(output["status"]["state"], "cancelled_before_dispatch");
    assert_eq!(output["reserved_bytes"], 0);
    assert_eq!(output["request"], serde_json::to_value(&request)?);
    assert_eq!(cancelled.intent, intent_commitment(&request)?);
    drop(store);

    let store = TeamContributionStore::open_existing(directory.path())?;
    let evidence = Evidence::default();
    for replay in [
        store.cancel_before_dispatch(&authority, &grant, &request)?,
        store
            .receipt(&authority, &request)?
            .ok_or("missing cancellation")?,
        store.execute(&authority, &evidence, &request)?,
    ] {
        assert_eq!(serde_json::to_value(replay)?, output);
    }
    let mut widened = request.clone();
    widened.artifact = grant.artifact;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &widened),
        Err(TeamError::Conflict)
    ));
    assert!(matches!(
        store.execute(&authority, &evidence, &widened),
        Err(TeamError::Conflict)
    ));
    assert_eq!(evidence.0.get(), 0);

    // The sibling reserves 8 of 10 bytes. Charging even the narrower
    // cancelled request would prevent this separately approved occurrence.
    grant.occurrence = NonZeroU64::new(2).ok_or("sibling occurrence")?;
    store.replace_grant(&authority, None, &grant)?;
    let mut sibling = widened;
    sibling.occurrence = grant.occurrence;
    let verified = store.execute(&authority, &evidence, &sibling)?;
    assert!(matches!(
        verified.status,
        ContributionStatus::Verified { .. }
    ));
    assert_eq!(evidence.0.get(), 1);
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &sibling),
        Err(TeamError::AlreadyStarted)
    ));
    assert_eq!(
        serde_json::to_value(store.receipt(&authority, &sibling)?)?,
        serde_json::to_value(verified)?
    );
    assert_eq!(
        serde_json::to_value(store.receipt(&authority, &request)?)?,
        output
    );
    Ok(())
}

#[test]
fn cancellation_needs_current_owner_exact_grant_and_an_unexpired_commit() -> TestResult {
    let (mut authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::Denied)
    ));
    store.replace_grant(&authority, None, &grant)?;
    authority.owner = false;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::Denied)
    ));
    authority.owner = true;
    let mut other = request.clone();
    other.recipient.config_revision = NonZeroU64::new(2).ok_or("other revision")?;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &other),
        Err(TeamError::Denied)
    ));
    let mut edited = grant.clone();
    edited.expires_at = Timestamp::from_second(200)?;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &edited, &request),
        Err(TeamError::Denied)
    ));
    authority.expire_after(1, grant.expires_at);
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::Denied)
    ));
    authority.expiry = None;
    assert!(store.receipt(&authority, &request)?.is_none());
    edited.revoked = true;
    edited.revision = NonZeroU64::new(2).ok_or("revocation revision")?;
    store.replace_grant(&authority, Some(grant.revision), &edited)?;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::Denied)
    ));
    other = request;
    other.grant_revision = edited.revision;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &edited, &other),
        Err(TeamError::Denied)
    ));
    Ok(())
}

#[test]
fn cancellation_never_replaces_a_failed_read_or_releases_its_allowance() -> TestResult {
    struct Unavailable;
    impl ApprovedArtifactReader for Unavailable {
        fn verify(&self, _: &ApprovedArtifact) -> TeamResult<ArtifactRead> {
            Err(TeamError::Evidence)
        }
    }
    let (authority, mut grant, mut request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let failed = store.execute(&authority, &Unavailable, &request)?;
    assert!(matches!(failed.status, ContributionStatus::Failed));
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::AlreadyStarted)
    ));
    grant.occurrence = NonZeroU64::new(2).ok_or("sibling occurrence")?;
    request.occurrence = grant.occurrence;
    store.replace_grant(&authority, None, &grant)?;
    assert!(matches!(
        store.execute(&authority, &Unavailable, &request),
        Err(TeamError::Budget)
    ));
    Ok(())
}

#[test]
fn cancellation_and_reservation_are_serialized_and_zero_is_only_for_cancellation() -> TestResult {
    let (authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
    let writer = store.store.lock(&selector)?;
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::Storage(StoreError::Contended { .. }))
    ));
    drop(writer);
    assert!(store.receipt(&authority, &request)?.is_none());
    let mut row = store.cancel_before_dispatch(&authority, &grant, &request)?;
    row.reserved_bytes = request.artifact.max_bytes.get();
    assert!(matches!(
        reserved(&[row.clone()]),
        Err(TeamError::InvalidLedger)
    ));
    row.status = ContributionStatus::Pending;
    row.reserved_bytes = 0;
    assert!(matches!(reserved(&[row]), Err(TeamError::InvalidLedger)));
    Ok(())
}

#[test]
fn team_publish_rechecks_the_owner_deadline_at_commit_and_before_reply() -> TestResult {
    let (mut authority, grant, _) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    for fresh in 0..=3 {
        authority.expire_after(fresh, grant.expires_at);
        let mut published = false;
        let result =
            store.with_approved_artifact_checked(&authority, &grant, |artifact, current| {
                assert_eq!(artifact.digest, grant.artifact.digest);
                if !current() {
                    return Err(TeamError::Denied);
                }
                published = true;
                Ok(())
            });
        assert_eq!(published, fresh >= 2);
        if fresh < 3 {
            assert!(matches!(result, Err(TeamError::Denied)));
        } else {
            result?;
        }
    }
    authority.expire_after(1, grant.expires_at);
    assert!(matches!(
        store.with_approved_artifact(&authority, &grant, |_| Ok(())),
        Err(TeamError::Denied)
    ));
    Ok(())
}

#[test]
fn team_grant_deadline_fences_the_commit_but_allows_late_revocation() -> TestResult {
    let (mut authority, mut grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
    authority.expire_after(1, grant.expires_at);
    assert!(matches!(
        store.replace_grant(&authority, None, &grant),
        Err(TeamError::Denied)
    ));
    assert!(store.read_ledger(&selector)?.is_none());
    authority.expiry = None;
    store.replace_grant(&authority, None, &grant)?;
    authority.now = grant.expires_at;
    grant.revoked = true;
    grant.revision = NonZeroU64::new(2).ok_or("revocation revision")?;
    store.replace_grant(&authority, Some(request.grant_revision), &grant)?;
    let ledger = store.read_ledger(&selector)?.ok_or("missing revocation")?;
    assert!(ledger.grants.contains(&grant));
    Ok(())
}

#[test]
fn team_deadline_fences_pending_dispatch_result_and_reply_across_restart() -> TestResult {
    enum Snapshot {
        Empty,
        Pending,
        Verified,
    }

    // Sample one admits the exact grant. Expire at each subsequent boundary.
    for (fresh_samples, expected_reads, snapshot) in [
        (1, 0, Snapshot::Empty),    // Pending rename
        (2, 0, Snapshot::Pending),  // dispatch after directory sync
        (3, 1, Snapshot::Pending),  // reader returned
        (4, 1, Snapshot::Pending),  // terminal receipt rename
        (5, 1, Snapshot::Verified), // committed, but too late to return the result
    ] {
        let (mut authority, grant, request) = fixture()?;
        let directory = tempfile::tempdir()?;
        let store = TeamContributionStore::open(directory.path())?;
        store.replace_grant(&authority, None, &grant)?;
        let evidence = Evidence::default();
        authority.expire_after(fresh_samples, grant.expires_at);
        assert!(matches!(
            store.execute(&authority, &evidence, &request),
            Err(TeamError::Denied)
        ));
        assert_eq!(
            evidence.0.get(),
            expected_reads,
            "after {fresh_samples} samples"
        );
        drop(store);

        let store = TeamContributionStore::open_existing(directory.path())?;
        assert!(matches!(
            store.receipt(&authority, &request),
            Err(TeamError::Denied)
        ));
        assert!(matches!(
            store.execute(&authority, &evidence, &request),
            Err(TeamError::Denied)
        ));
        assert_eq!(evidence.0.get(), expected_reads);
        // Inspect only the fixture's private snapshot, without renewing authority.
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        let ledger = store.read_ledger(&selector)?.ok_or("missing ledger")?;
        let status = matching_receipt(&ledger, &request)?.map(|row| row.status);
        let charge = reserved(&ledger.entries)?;
        match snapshot {
            Snapshot::Empty => {
                assert!(status.is_none());
                assert_eq!(charge, 0);
            }
            Snapshot::Pending => {
                assert!(matches!(status, Some(ContributionStatus::Pending)));
                assert_eq!(charge, u64::from(request.artifact.max_bytes.get()));
            }
            Snapshot::Verified => {
                assert!(matches!(status, Some(ContributionStatus::Verified { .. })));
                assert_eq!(charge, 3);
            }
        }
    }
    Ok(())
}

#[test]
fn renewed_team_grant_cannot_resume_or_refund_a_pending_occurrence() -> TestResult {
    let (mut authority, mut grant, mut request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let evidence = Evidence::default();
    authority.expire_after(2, grant.expires_at);
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Denied)
    ));
    drop(store);
    let store = TeamContributionStore::open_existing(directory.path())?;
    authority.expiry = None;
    authority.now = grant.expires_at;
    grant.revision = NonZeroU64::new(2).ok_or("renewed revision")?;
    grant.expires_at = Timestamp::from_second(200)?;
    store.replace_grant(&authority, Some(request.grant_revision), &grant)?;
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Denied)
    ));
    request.grant_revision = grant.revision;
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Conflict)
    ));
    assert!(matches!(
        store.cancel_before_dispatch(&authority, &grant, &request),
        Err(TeamError::Conflict)
    ));
    grant.occurrence = NonZeroU64::new(2).ok_or("sibling occurrence")?;
    grant.revision = NonZeroU64::MIN;
    request.occurrence = grant.occurrence;
    request.grant_revision = grant.revision;
    store.replace_grant(&authority, None, &grant)?;
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Budget)
    ));
    assert_eq!(evidence.0.get(), 0);
    Ok(())
}

#[test]
fn team_receipt_and_deduplicated_reply_recheck_expiry_before_disclosure() -> TestResult {
    let (mut authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    let evidence = Evidence::default();
    store.execute(&authority, &evidence, &request)?;
    authority.expire_after(1, grant.expires_at);
    assert!(matches!(
        store.receipt(&authority, &request),
        Err(TeamError::Denied)
    ));
    authority.expire_after(1, grant.expires_at);
    assert!(matches!(
        store.execute(&authority, &evidence, &request),
        Err(TeamError::Denied)
    ));
    assert_eq!(evidence.0.get(), 1);
    Ok(())
}

#[test]
fn team_cancel_acknowledgement_and_replay_stop_at_expiry() -> TestResult {
    let (mut authority, grant, request) = fixture()?;
    let directory = tempfile::tempdir()?;
    let store = TeamContributionStore::open(directory.path())?;
    store.replace_grant(&authority, None, &grant)?;
    // The cancellation is published before its acknowledgement expires.
    // A replay still requires a current grant before returning that receipt.
    for samples in [2, 1] {
        authority.expire_after(samples, grant.expires_at);
        assert!(matches!(
            store.cancel_before_dispatch(&authority, &grant, &request),
            Err(TeamError::Denied)
        ));
    }
    let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
    let ledger = store.read_ledger(&selector)?.ok_or("missing ledger")?;
    assert_eq!(ledger.entries.len(), 1);
    let row = matching_receipt(&ledger, &request)?.ok_or("missing cancellation")?;
    assert!(matches!(
        row.status,
        ContributionStatus::CancelledBeforeDispatch
    ));
    assert_eq!(reserved(&ledger.entries)?, 0);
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
