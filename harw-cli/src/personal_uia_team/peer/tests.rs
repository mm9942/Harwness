//! Two private owner roots, the real JobAdmissionService, file-backed leases
//! and restoration at the lost-ack boundaries. No network or provider needed.
use std::{
    fs,
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::PermissionsExt as _,
};

use harw_plan::{PlanId, RevisionId, TaskId};
use harw_plan_bridge::team_contribution::{ApprovedArtifact, ContributionRequest, TeamPeer};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope, CoordinatorRef,
};
use harw_session_store::{JobListQuery, JobStore};
use harw_types::{ContentDigest, NodeId, TenantId};
use jiff::{SignedDuration, Timestamp};

use super::super::{RecordStore, open_private};
use super::{grant::Purpose, journal::Binding, *};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const TEXT: &[u8] = b"private one  \nline\t\nlast\n";

fn party(name: &str, fingerprint: u8) -> TestResult<TeamPeer> {
    let node = NodeId::try_from_str(format!("coordinator-{name}"))?;
    Ok(TeamPeer {
        instance: AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [fingerprint; 32],
                    tenant: TenantId::from_str("tenant"),
                    user_id: "owner".into(),
                },
                instance_id: AssistantInstanceId::parse(name)?,
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [fingerprint; 32],
                epoch: NonZeroU64::MIN,
            },
        },
        config_revision: NonZeroU64::MIN,
    })
}

fn grant() -> TestResult<Grant> {
    Ok(Grant {
        purpose: Purpose::TextReviewV1,
        request: ContributionRequest {
            team_id: "review".into(),
            project: "project".into(),
            plan_id: PlanId::parse("release")?,
            plan_revision: RevisionId::new(4),
            step: TaskId::new("evidence"),
            contribution_revision: NonZeroU64::MIN,
            occurrence: NonZeroU64::MIN,
            issuer: party("first", 1)?,
            recipient: party("second", 2)?,
            grant_revision: NonZeroU64::MIN,
            artifact: ApprovedArtifact {
                digest: ContentDigest::of(TEXT),
                max_bytes: NonZeroU32::new(64).ok_or("bytes")?,
            },
            work: None,
        },
        source: Endpoint {
            node: NodeId::from_str("first-service"),
            key_fingerprint: ContentDigest::of(b"first-key"),
        },
        destination: Destination {
            identity: Endpoint {
                node: NodeId::from_str("second-service"),
                key_fingerprint: ContentDigest::of(b"second-key"),
            },
            service: "test-internal".into(),
            locator_generation: NonZeroU64::MIN,
            locator_digest: ContentDigest::of(b"locator"),
        },
        recipient_grant_revision: NonZeroU64::MIN,
        expires_at: Timestamp::now().checked_add(SignedDuration::from_secs(600))?,
        team_bytes: NonZeroU64::new(96).ok_or("team bytes")?,
        team_parallel: NonZeroU32::new(2).ok_or("parallelism")?,
        allow_origin_cancel: true,
    })
}

fn open(path: &Path, grant: &Grant, side: Side, create: bool) -> TestResult<Journal> {
    if create {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(Journal::at(
        &open_private(path)?,
        path,
        &grant.party(side).instance.key.scope,
        create,
    )?)
}

fn approve(journal: &mut Journal, grant: &Grant, side: Side) -> TestResult<usize> {
    let source = journal.root.join("shared.txt");
    fs::write(&source, TEXT)?;
    Ok(journal.authorize(
        grant.clone(),
        side,
        Binding {
            device: DeviceId::from_str("owner-device"),
            membership_revision: 1,
            device_key: [9; 32],
        },
        &source,
        &|| true,
    )?)
}

fn run(journal: &mut Journal, index: usize, action: Action) -> TestResult<Receipt> {
    Ok(jobs::handle(journal, index, action, None, &|| true)?)
}

/// Set the stored switch directly. The reviewed command has its own test.
fn pause_work(target: &Target, paused: bool) -> TestResult {
    let epoch = RecordStore::new(&target.remote_dir().join("host")).durable_epoch()?;
    target.with_current_catalog(|catalog, record| {
        let current = catalog.work_intake(record)?;
        catalog.change_work_intake(record, current, paused, epoch, None)
    })?;
    Ok(())
}

pub(crate) fn recipient_receipt_fixture(
    home: &Path,
    target: &Target,
    recipient: AssistantInstanceRef,
    revision: NonZeroU64,
) -> TestResult<harw_job_runtime::StoredJob> {
    let mut grant = grant()?;
    let issuer = &mut grant.request.issuer.instance.key.scope;
    issuer.tenant = recipient.key.scope.tenant.clone();
    issuer.user_id = recipient.key.scope.user_id.clone();
    grant.request.recipient.instance = recipient;
    grant.request.recipient.config_revision = target.record().config_revision;
    grant.recipient_grant_revision = revision;
    let from = home.join("fixture.txt");
    fs::write(&from, TEXT)?;
    let local = Local {
        home,
        target,
        grant: &grant,
        command: &Operation::Authorize {
            side: Side::Recipient,
            from,
        },
    };
    let ticket = grant.ticket()?;
    let check = |action| {
        with_owner(home, target, None, false, false, |owner, journal| {
            let index = journal.index(&ticket, Side::Recipient)?;
            owner.check_new_work(journal.entry(index)?, action)
        })
    };
    // Paused new work keeps the grant, observation and cancellation available.
    pause_work(target, true)?;
    local.run_local()?;
    check(Action::Inspect)?;
    check(Action::Cancel)?;
    assert!(matches!(check(Action::Admit), Err(TeamError::Denied)));
    pause_work(target, false)?;
    check(Action::Admit)?;
    let mut journal = Journal::open(target, false)?;
    let index = journal.index(&ticket, Side::Recipient)?;
    assert!(workbench::summary(&journal, journal.for_work(&ticket.work_id)?).is_err());
    let placement = run(&mut journal, index, Action::Admit)?
        .status
        .placement()
        .ok_or("lease")?;
    run(&mut journal, index, Action::Execute { placement })?;
    let job = JobStore::new(&journal.root).get(&ticket.work_id)?;
    // `with_owner` opens and locks the journal itself.
    drop(journal);
    // The settled occurrence is only reported again.
    pause_work(target, true)?;
    check(Action::Admit)?;
    pause_work(target, false)?;
    Ok(job)
}

#[test]
fn two_owners_restore_one_attempt_after_both_lost_responses() -> TestResult {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    let recipient = temp.path().join("recipient");
    let grant = grant()?;
    let ticket = grant.ticket()?;
    let mut source = open(&origin, &grant, Side::Origin, true)?;
    let a = approve(&mut source, &grant, Side::Origin)?;
    source.prepare(a, Action::Admit, &|| true)?;
    drop(source);
    let mut target = open(&recipient, &grant, Side::Recipient, true)?;
    let b = approve(&mut target, &grant, Side::Recipient)?;
    assert_eq!(run(&mut target, b, Action::Inspect)?.status, State::Unseen);
    let first = run(&mut target, b, Action::Admit)?;
    let placement = first.status.placement().ok_or("placement")?;
    let jobs = JobStore::new(&target.root);
    let job = jobs.get(&ticket.work_id)?;
    assert!(job.admits_endpoint_attempt(
        1,
        placement.lease_epoch.get(),
        placement.lease_commitment,
        Timestamp::now()
    ));
    assert_eq!(job.job.budget.max_tokens, Some(0));
    assert_eq!(job.job.budget.max_tool_calls, Some(0));
    drop(target);

    let mut source = open(&origin, &grant, Side::Origin, false)?;
    assert_eq!(source.entry(a)?.charged(), 64);
    assert_eq!(source.entry(a)?.awaiting_receipt, Some(Action::Admit));
    assert!(source.prepare(a, Action::Admit, &|| true).is_err());
    let mut target = open(&recipient, &grant, Side::Recipient, false)?;
    assert_eq!(run(&mut target, b, Action::Inspect)?, first);
    assert_eq!(run(&mut target, b, Action::Admit)?, first);
    source.record(a, first, &|| true)?;
    assert_eq!(source.entry(a)?.awaiting_receipt, None);
    let mut wrong = placement;
    wrong.lease_commitment = ContentDigest::of(b"not this lease");
    assert!(run(&mut target, b, Action::Execute { placement: wrong }).is_err());
    let done = run(&mut target, b, Action::Execute { placement })?;
    assert!(source.record(a, done.clone(), &|| true).is_err());
    source.prepare(a, Action::Execute { placement }, &|| true)?;
    let State::Reviewed { review, .. } = done.status else {
        return Err("result".into());
    };
    assert_eq!(review.lines, 3);
    assert_eq!(review.trailing_whitespace_lines, 2);
    assert_eq!(review.longest_line_bytes, 13);
    let encoded = serde_json::to_string(&done)?;
    assert!(!encoded.contains("private one") && !encoded.contains("nonce"));
    let terminal = jobs.get(&ticket.work_id)?;
    assert!(terminal.lease.is_none());
    drop(target);
    drop(source);

    let mut target = open(&recipient, &grant, Side::Recipient, false)?;
    let mut source = open(&origin, &grant, Side::Origin, false)?;
    assert_eq!(source.entry(a)?.charged(), 64);
    let observed = run(&mut target, b, Action::Inspect)?;
    assert_eq!(
        source.entry(a)?.awaiting_receipt,
        Some(Action::Execute { placement })
    );
    assert!(
        source
            .prepare(a, Action::Execute { placement }, &|| true)
            .is_err()
    );
    assert_eq!(observed, done);
    assert_eq!(
        workbench::summary(&source, source.for_work(&ticket.work_id)?)?,
        json!({"kind": "peer_origin_receipt", "state": "outcome_unknown",
            "revision": null, "updated_at": null})
    );
    assert_eq!(run(&mut target, b, Action::Execute { placement })?, done);
    assert_eq!(run(&mut target, b, Action::Cancel)?, done);
    assert!(jobs.get(&ticket.work_id)? == terminal);
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    let mut forged = review;
    forged.lines += 1;
    let altered = Receipt::new(
        ticket.clone(),
        State::Reviewed {
            placement,
            review: forged,
        },
    )?;
    assert!(source.record(a, altered, &|| true).is_err());
    source.record(a, observed, &|| true)?;
    assert_eq!(source.entry(a)?.awaiting_receipt, None);
    source.record(a, done, &|| true)?;
    assert_eq!(
        workbench::summary(&source, source.for_work(&ticket.work_id)?)?,
        json!({"kind": "peer_origin_receipt", "state": "completed",
            "revision": null, "updated_at": null})
    );
    assert_eq!(source.entry(a)?.charged(), TEXT.len() as u64);
    assert_eq!(target.entry(b)?.charged(), TEXT.len() as u64);
    source.entry_mut(a)?.revoked = true;
    source.save(&|| true)?;
    let row = source.entry(a)?;
    let budget = accounting(row, &row.owner)?;
    assert_eq!(
        budget,
        json!({
            "side": "origin",
            "terminal": true,
            "held_bytes": 0,
            "settled_bytes": TEXT.len(),
            "cancel_requested": false,
            "awaiting_receipt": false,
            "revoked": true,
        })
    );
    let mut reenrolled = row.owner.clone();
    reenrolled.membership_revision += 1;
    assert!(accounting(row, &reenrolled).is_err());
    assert!(
        source
            .record(a, Receipt::new(ticket, State::Unseen)?, &|| true)
            .is_err()
    );
    Ok(())
}

#[test]
fn owner_keeps_independent_capacity_across_teams_and_instances() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut grant = grant()?;
    let mut owner = open(temp.path(), &grant, Side::Origin, true)?;
    for team in 0..4 {
        grant.request.team_id = format!("team-{team}");
        let index = approve(&mut owner, &grant, Side::Origin)?;
        owner.prepare(index, Action::Admit, &|| true)?;
    }
    grant.request.team_id = "another".to_owned();
    let excess = approve(&mut owner, &grant, Side::Origin)?;
    assert!(matches!(
        owner.prepare(excess, Action::Admit, &|| true),
        Err(TeamError::Budget)
    ));
    drop(owner);
    let mut owner = open(temp.path(), &grant, Side::Origin, false)?;
    assert_eq!(owner.entry(excess)?.charged(), 0);
    grant.request.issuer.instance.key.instance_id = AssistantInstanceId::parse("third")?;
    let index = approve(&mut owner, &grant, Side::Origin)?;
    owner.prepare(index, Action::Admit, &|| true)?;
    assert_eq!(owner.entry(index)?.charged(), 64);
    Ok(())
}

#[test]
fn rolling_back_a_valid_owner_journal_cannot_release_an_outstanding_reservation() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = grant()?;
    let mut owner = open(temp.path(), &grant, Side::Origin, true)?;
    let index = approve(&mut owner, &grant, Side::Origin)?;
    let store =
        harw_job_store::RecordStore::<()>::open_existing_ambient(&owner.root)?.ok_or("journal")?;
    let old = store
        .read_sidecar("peer", "reservations")?
        .ok_or("reservation")?;
    owner.prepare(index, Action::Admit, &|| true)?;
    drop(owner);
    store.write_sidecar("peer", "reservations", &old)?;
    assert!(open(temp.path(), &grant, Side::Origin, false).is_err());
    assert!(open(temp.path(), &grant, Side::Origin, true).is_err());
    Ok(())
}

#[test]
fn partition_never_refunds_missing_or_unconfirmed_receipts() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = grant()?;
    let mut other = grant.clone();
    other.request.occurrence = NonZeroU64::new(2).ok_or("occurrence")?;
    let mut journal = open(temp.path(), &grant, Side::Origin, true)?;
    let first = approve(&mut journal, &grant, Side::Origin)?;
    let second = approve(&mut journal, &other, Side::Origin)?;
    journal.reserve(first, &|| true)?;
    journal.reserve(first, &|| true)?;
    journal.record(
        first,
        Receipt::new(grant.ticket()?, State::Unseen)?,
        &|| true,
    )?;
    assert!(matches!(
        journal.reserve(second, &|| true),
        Err(TeamError::Budget)
    ));
    drop(journal);
    let mut journal = open(temp.path(), &grant, Side::Origin, false)?;
    assert_eq!(journal.entry(first)?.charged(), 64);
    assert_eq!(journal.entry(second)?.charged(), 0);
    journal.record(
        first,
        Receipt::new(grant.ticket()?, State::CancelledBeforeAdmission)?,
        &|| true,
    )?;
    journal.reserve(second, &|| true)?;
    assert_eq!(journal.entry(first)?.charged(), 0);
    assert!(journal.reserve(first, &|| true).is_err());
    Ok(())
}

#[test]
fn local_owner_can_fence_one_claim_without_remote_cancel_or_affecting_another() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut grant = grant()?;
    grant.allow_origin_cancel = false;
    grant.team_bytes = NonZeroU64::new(128).ok_or("pool")?;
    let mut other = grant.clone();
    other.request.occurrence = NonZeroU64::new(2).ok_or("occurrence")?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let a = approve(&mut journal, &grant, Side::Recipient)?;
    let b = approve(&mut journal, &other, Side::Recipient)?;
    let placement = run(&mut journal, a, Action::Admit)?
        .status
        .placement()
        .ok_or("lease")?;
    let concurrent = run(&mut journal, b, Action::Admit)?;
    assert!(run(&mut journal, a, Action::Cancel).is_err());
    let cancelled = jobs::handle(
        &mut journal,
        a,
        Action::Cancel,
        Some(ApprovalActor::Operator {
            id: "local-owner".into(),
        }),
        &|| true,
    )?;
    assert_eq!(
        cancelled.status,
        State::Cancelled {
            placement: Some(placement),
            started: false
        }
    );
    assert_eq!(journal.entry(a)?.charged(), 0);
    assert_eq!(
        run(&mut journal, a, Action::Execute { placement })?,
        cancelled
    );
    let jobs = JobStore::new(&journal.root);
    assert!(
        jobs.with_admitted_endpoint_attempt(
            &grant.ticket()?.work_id,
            1,
            1,
            placement.lease_commitment,
            |_| (),
        )?
        .is_none()
    );
    assert_eq!(run(&mut journal, b, Action::Inspect)?, concurrent);
    journal.entry_mut(b)?.revoked = true;
    journal.save(&|| true)?;
    assert!(run(&mut journal, b, Action::Inspect).is_err());
    assert!(approve(&mut journal, &other, Side::Recipient).is_err());
    Ok(())
}

#[test]
fn no_reexecution_after_interruption_at_read_boundary() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = grant()?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let index = approve(&mut journal, &grant, Side::Recipient)?;
    let placement = run(&mut journal, index, Action::Admit)?
        .status
        .placement()
        .ok_or("lease")?;
    let unknown = Receipt::new(grant.ticket()?, State::Uncertain { placement })?;
    journal.record(index, unknown.clone(), &|| true)?;
    drop(journal);
    let mut journal = open(temp.path(), &grant, Side::Recipient, false)?;
    assert_eq!(
        run(&mut journal, index, Action::Execute { placement })?,
        unknown
    );
    let stop = run(&mut journal, index, Action::Cancel)?;
    assert!(matches!(
        stop.status,
        State::Cancelled { started: true, .. }
    ));
    assert_eq!(journal.entry(index)?.charged(), 64);
    Ok(())
}

#[test]
fn a_remote_grant_never_covers_two_instances_on_one_coordinator() -> TestResult {
    let mut grant = grant()?;
    grant.validate()?;
    let issuer = grant.request.issuer.instance.clone();
    let recipient = &mut grant.request.recipient.instance;
    recipient.key.scope = issuer.key.scope;
    recipient.coordinator = issuer.coordinator;
    recipient.validate()?;
    assert!(recipient.key.instance_id != issuer.key.instance_id);
    assert!(matches!(grant.validate(), Err(TeamError::Denied)));
    assert!(matches!(grant.ticket(), Err(TeamError::Denied)));
    Ok(())
}

#[test]
fn grants_are_exact_and_cannot_rebind_the_slot_or_widen_the_schema() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = grant()?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let index = approve(&mut journal, &grant, Side::Recipient)?;
    let denied = run(&mut journal, index, Action::Cancel)?;
    assert_eq!(denied.status, State::CancelledBeforeAdmission);
    assert_eq!(run(&mut journal, index, Action::Admit)?, denied);
    assert!(
        JobStore::new(&journal.root)
            .list(&JobListQuery::default())?
            .jobs
            .is_empty()
    );
    let mut changed = grant.clone();
    changed.request.issuer.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
    assert_eq!(changed.logical_key()?, grant.logical_key()?);
    assert_ne!(changed.ticket()?.operation, grant.ticket()?.operation);
    assert!(approve(&mut journal, &changed, Side::Recipient).is_err());
    changed.request.recipient.instance.key.scope.user_id = "another-owner".into();
    assert!(changed.validate().is_err());
    let mut forged = grant.ticket()?;
    forged.attempt = NonZeroU32::new(2).ok_or("attempt")?;
    assert!(journal.index(&forged, Side::Recipient).is_err());
    let mut message = serde_json::to_value(Command {
        ticket: grant.ticket()?,
        operation: Action::Admit,
    })?;
    message["approval"] = json!(true);
    assert!(serde_json::from_value::<Command>(message).is_err());
    Ok(())
}
