//! Two private owner roots, the real JobAdmissionService, file-backed leases
//! and restoration at the lost-ack boundaries. No network or provider needed.
use std::{
    fs,
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::PermissionsExt as _,
};

use harw_plan::{Criterion, Goal, GoalStatus, PlanId, RevisionId, TaskId};
use harw_plan_bridge::team_contribution::{
    ApprovedArtifact, ContributionRequest, ContributionSpec, ReturnSchema, TeamPeer,
};
use harw_protocol::{
    internal_probe::peer_work::{DeclineReason, EgressTarget, PeerEgress, Placement, WorkUse},
    uia::{
        AssistantCheckOutcome, AssistantContributionCheck, AssistantContributionKind,
        AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
        AssistantWorkOutcome, CoordinatorRef,
    },
};
use harw_session_store::{JobListQuery, JobStore};
use harw_types::{ContentDigest, NodeId, TenantId};
use jiff::{SignedDuration, Timestamp};

use super::super::{RecordStore, open_private};
use super::{
    authority::admits_epoch,
    grant::{GOAL_PLAN, GOAL_STEP, Purpose, WorkLimits},
    journal::{Binding, Handover},
    outbox::{Next, next},
    *,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const TEXT: &[u8] = b"private one  \nline\t\nlast\n";
const OTHER: &[u8] = b"private two\n";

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
        limits: None,
        goal: None,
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
    let mut sources = Vec::new();
    for (index, (_, text)) in grant.request.artifacts().zip([TEXT, OTHER]).enumerate() {
        let source = journal.root.join(format!("shared-{index}.txt"));
        fs::write(&source, text)?;
        sources.push(source);
    }
    Ok(journal.authorize(
        grant.clone(),
        side,
        Binding {
            device: DeviceId::from_str("owner-device"),
            membership_revision: 1,
            device_key: [9; 32],
        },
        &sources,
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
            from: vec![from],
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
        terms: None,
    })?;
    message["approval"] = json!(true);
    assert!(serde_json::from_value::<Command>(message).is_err());
    Ok(())
}

/// One review of two artifacts by the model of the recipient.
fn work_grant() -> TestResult<Grant> {
    let mut grant = grant()?;
    grant.purpose = Purpose::AssistantWorkV1;
    grant.request.work = Some(Box::new(ContributionSpec {
        request_id: "request-1".into(),
        kind: AssistantContributionKind::Review,
        return_schema: ReturnSchema::FindingsV1,
        brief: "Compare both notes.".into(),
        criteria: vec!["Dates agree".into()],
        dependencies: Vec::new(),
        artifacts: vec![ApprovedArtifact {
            digest: ContentDigest::of(OTHER),
            max_bytes: NonZeroU32::new(32).ok_or("bytes")?,
        }],
        max_tokens: NonZeroU64::new(4000).ok_or("tokens")?,
        wall_secs: NonZeroU32::new(60).ok_or("wall")?,
        deadline: grant.expires_at,
    }));
    grant.limits = Some(WorkLimits {
        egress: PeerEgress {
            to: EgressTarget::RecipientModel,
            max_bytes: NonZeroU64::new(1000).ok_or("egress")?,
        },
        max_cost_micro_usd: None,
        depth: 0,
        ancestry: Vec::new(),
    });
    grant.expires_at = UNTIL_REVOKED;
    Ok(grant)
}

fn accept(more: &str) -> TestResult<Accept> {
    let accept = Accept::fixture(&format!(
        "assistant = \"second\"\npurpose = \"review\"\nmax_tokens = 4000\nmax_wall_secs = 60\nmax_bytes = 96\n{more}"
    ))?;
    assert!(accept.valid());
    Ok(accept)
}

fn offer(journal: &mut Journal, index: usize, accept: Option<&Accept>) -> TestResult<Receipt> {
    Ok(work::offer(journal, index, accept, false, true, &|| true)?)
}

fn finding() -> ContributionResult {
    ContributionResult {
        findings: vec!["One date differs.".into()],
        limitations: Vec::new(),
        open_questions: Vec::new(),
        checks: vec![AssistantContributionCheck {
            criterion: "Dates agree".into(),
            outcome: AssistantCheckOutcome::NotMet,
            note: None,
        }],
    }
}

fn stop(journal: &mut Journal, index: usize) -> TestResult<Receipt> {
    let owner = ApprovalActor::Operator {
        id: "local-owner".into(),
    };
    Ok(jobs::handle(
        journal,
        index,
        Action::Cancel,
        Some(owner),
        &|| true,
    )?)
}

fn job_count(journal: &Journal) -> TestResult<usize> {
    let jobs = JobStore::new(&journal.root).list(&JobListQuery::default())?;
    Ok(jobs.jobs.len())
}

#[test]
fn a_text_review_never_carries_model_work() -> TestResult {
    let work = work_grant()?;
    work.validate()?;
    let plain = grant()?;
    plain.validate()?;
    let value = serde_json::to_value(&plain)?;
    assert!(value.get("limits").is_none());
    assert!(value["request"].get("work").is_none());
    let command = serde_json::to_value(plain.command(Action::Admit)?)?;
    assert!(command.get("terms").is_none());

    let mut review = plain.clone();
    review.request.work = work.request.work.clone();
    assert!(matches!(review.validate(), Err(TeamError::Denied)));
    let mut review = plain;
    review.limits = work.limits.clone();
    assert!(matches!(review.validate(), Err(TeamError::Denied)));
    for part in [true, false] {
        let mut partial = work.clone();
        if part {
            partial.limits = None;
        } else {
            partial.request.work = None;
        }
        assert!(matches!(partial.validate(), Err(TeamError::Denied)));
    }
    Ok(())
}

#[test]
fn only_model_work_without_an_end_outlives_a_restart() -> TestResult {
    let later = NonZeroU64::new(2).ok_or("epoch")?;
    let work = work_grant()?;
    let mut value = serde_json::to_value(&work)?;
    value
        .as_object_mut()
        .ok_or("grant")?
        .remove("expires_at")
        .ok_or("the end is always written")?;
    let open: Grant = serde_json::from_value(value)?;
    assert!(open == work && open.expires_at == UNTIL_REVOKED);
    let mut ending = work.clone();
    ending.expires_at = Timestamp::now().checked_add(SignedDuration::from_secs(7200))?;
    ending.validate()?;
    let mut review = grant()?;
    review.expires_at = UNTIL_REVOKED;
    for (grant, fresh) in [(&open, true), (&ending, false), (&review, false)] {
        assert_eq!(admits_epoch(grant, Side::Recipient, later, true), fresh);
        assert!(admits_epoch(grant, Side::Recipient, later, false));
        assert!(admits_epoch(grant, Side::Recipient, NonZeroU64::MIN, true));
    }
    let mut future = open;
    future.request.recipient.instance.coordinator.epoch = later;
    assert!(!admits_epoch(
        &future,
        Side::Recipient,
        NonZeroU64::MIN,
        false
    ));
    Ok(())
}

#[test]
fn a_declined_request_reserves_nothing_and_stays_declined() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = work_grant()?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let source = journal.root.join("only.txt");
    fs::write(&source, TEXT)?;
    let owner = Binding {
        device: DeviceId::from_str("owner-device"),
        membership_revision: 1,
        device_key: [9; 32],
    };
    let one = journal.authorize(grant.clone(), Side::Recipient, owner, &[source], &|| true);
    assert!(matches!(one, Err(TeamError::Evidence)));
    let index = approve(&mut journal, &grant, Side::Recipient)?;
    assert!(run(&mut journal, index, Action::Admit).is_err());
    let declined = offer(&mut journal, index, None)?;
    assert_eq!(
        declined.status,
        State::Declined {
            reason: DeclineReason::PurposeNotAccepted
        }
    );
    assert!(declined.matches(&grant.command(Action::Admit)?));
    let accept = accept("")?;
    drop(journal);
    let mut journal = open(temp.path(), &grant, Side::Recipient, false)?;
    assert_eq!(offer(&mut journal, index, Some(&accept))?, declined);
    assert_eq!(run(&mut journal, index, Action::Inspect)?, declined);
    let row = journal.entry(index)?;
    assert!(!row.reserved && row.charged() == 0 && row.reserved_tokens() == 0);
    assert_eq!(job_count(&journal)?, 0);
    Ok(())
}

#[test]
fn waiting_work_holds_nothing_and_is_admitted_later() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut grant = work_grant()?;
    grant.team_bytes = NonZeroU64::new(192).ok_or("pool")?;
    let mut other = grant.clone();
    other.request.occurrence = NonZeroU64::new(2).ok_or("occurrence")?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let index = approve(&mut journal, &grant, Side::Recipient)?;
    let second = approve(&mut journal, &other, Side::Recipient)?;
    let ready = accept("")?;
    let paused = work::offer(&mut journal, index, Some(&ready), true, true, &|| true)?;
    assert_eq!(paused.status, State::Waiting);
    let clock = |hours: i64| -> TestResult<String> {
        let time = Timestamp::now().checked_add(SignedDuration::from_hours(hours))?;
        let zoned = time.to_zoned(jiff::tz::TimeZone::UTC);
        Ok(zoned.strftime("%H:%M").to_string())
    };
    let closed = accept(&format!(
        "[[available]]\nfrom = \"{}\"\nuntil = \"{}\"\n",
        clock(2)?,
        clock(3)?
    ))?;
    assert_eq!(offer(&mut journal, index, Some(&closed))?, paused);
    assert_eq!(run(&mut journal, index, Action::Inspect)?, paused);
    assert_eq!(journal.entry(index)?.charged(), 0);
    assert_eq!(job_count(&journal)?, 0);

    let admitted = offer(&mut journal, index, Some(&ready))?;
    assert_eq!(admitted.status, State::Reserved);
    // A pause ends nothing that is already admitted.
    let again = work::offer(&mut journal, index, Some(&ready), true, true, &|| true)?;
    assert_eq!(again, admitted);
    assert_eq!(journal.entry(index)?.charged(), 96);
    assert_eq!(job_count(&journal)?, 1);
    // One at a time is the default.
    assert_eq!(
        offer(&mut journal, second, Some(&ready))?.status,
        State::Waiting
    );
    stop(&mut journal, index)?;
    assert_eq!(
        offer(&mut journal, second, Some(&ready))?.status,
        State::Reserved
    );
    Ok(())
}

#[test]
fn a_stop_releases_only_work_that_was_not_claimed() -> TestResult {
    let accept = accept("")?;
    for claimed in [false, true] {
        let temp = tempfile::tempdir()?;
        let grant = work_grant()?;
        let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
        let index = approve(&mut journal, &grant, Side::Recipient)?;
        offer(&mut journal, index, Some(&accept))?;
        let claim = if claimed {
            work::begin(&mut journal, index, &|| true)?
        } else {
            None
        };
        let State::Cancelled { started, .. } = stop(&mut journal, index)?.status else {
            return Err("cancelled".into());
        };
        assert_eq!(started, claimed);
        let row = journal.entry(index)?;
        assert_eq!(row.charged(), if claimed { 96 } else { 0 });
        assert_eq!(row.reserved_tokens(), if claimed { 4000 } else { 0 });
        // Unknown for stopped work, zero for work that never started.
        assert_eq!(use_value(row).is_null(), claimed);
        if let Some(claim) = claim {
            assert!(!work::live(&JobStore::new(&journal.root), &claim));
            let late = work::settle(
                &mut journal,
                index,
                &claim,
                Some(finding()),
                Some(10),
                1,
                &|| true,
            );
            // The stop is the outcome. Nothing replaces it.
            assert!(late.is_ok_and(|receipt| matches!(receipt.status, State::Cancelled { .. })));
        }
        assert!(work::begin(&mut journal, index, &|| true)?.is_none());
    }
    Ok(())
}

#[test]
fn an_expired_attempt_is_uncertain_and_never_ready_again() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut grant = work_grant()?;
    let end = Timestamp::now().checked_add(SignedDuration::from_secs(3))?;
    grant.expires_at = end;
    grant.request.work.as_mut().ok_or("work")?.deadline = end;
    let accept = accept("")?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let index = approve(&mut journal, &grant, Side::Recipient)?;
    offer(&mut journal, index, Some(&accept))?;
    let claim = work::begin(&mut journal, index, &|| true)?.ok_or("claim")?;
    assert!(work::begin(&mut journal, index, &|| true)?.is_none());
    let running = offer(&mut journal, index, Some(&accept))?;
    let State::Running { placement } = running.status else {
        return Err("running".into());
    };
    while Timestamp::now() <= end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let uncertain = run(&mut journal, index, Action::Inspect)?;
    assert_eq!(uncertain.status, State::Uncertain { placement });
    assert_eq!(offer(&mut journal, index, Some(&accept))?, uncertain);
    assert!(work::begin(&mut journal, index, &|| true)?.is_none());
    assert!(
        work::settle(
            &mut journal,
            index,
            &claim,
            Some(finding()),
            Some(10),
            1,
            &|| true
        )
        .is_err()
    );
    drop(journal);
    let mut journal = open(temp.path(), &grant, Side::Recipient, false)?;
    assert_eq!(run(&mut journal, index, Action::Inspect)?, uncertain);
    assert_eq!(journal.entry(index)?.charged(), 96);
    assert_eq!(journal.entry(index)?.reserved_tokens(), 4000);
    assert!(use_value(journal.entry(index)?).is_null());
    Ok(())
}

#[test]
fn the_origin_keeps_exactly_the_result_that_was_settled() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = work_grant()?;
    let accept = accept("")?;
    let origin = temp.path().join("origin");
    let mut source = open(&origin, &grant, Side::Origin, true)?;
    let a = approve(&mut source, &grant, Side::Origin)?;
    source.prepare(a, Action::Admit, &|| true)?;
    let recipient = temp.path().join("recipient");
    let mut target = open(&recipient, &grant, Side::Recipient, true)?;
    let b = approve(&mut target, &grant, Side::Recipient)?;
    let admitted = offer(&mut target, b, Some(&accept))?;
    source.record(a, admitted, &|| true)?;
    let claim = work::begin(&mut target, b, &|| true)?.ok_or("claim")?;
    assert!(work::live(&JobStore::new(&target.root), &claim));
    let running = run(&mut target, b, Action::Inspect)?;
    let State::Running { placement } = running.status else {
        return Err("running".into());
    };
    source.record(a, running, &|| true)?;
    assert!(
        source
            .prepare(a, Action::Execute { placement }, &|| true)
            .is_err()
    );
    let done = work::settle(
        &mut target,
        b,
        &claim,
        Some(finding()),
        Some(1200),
        7,
        &|| true,
    )?;
    assert!(done.matches(&grant.command(Action::Inspect)?));
    assert!(done.output.as_deref() == Some(&finding()));
    assert_eq!(run(&mut target, b, Action::Inspect)?, done);

    let mut altered = done.clone();
    altered.output.as_mut().ok_or("output")?.findings[0].push('!');
    assert!(source.record(a, altered, &|| true).is_err());
    let mut missing = done.clone();
    missing.output = None;
    assert!(source.record(a, missing, &|| true).is_err());
    assert!(source.result(a)?.is_none());
    source.record(a, done.clone(), &|| true)?;
    source.record(a, done, &|| true)?;
    drop(source);
    let source = open(&origin, &grant, Side::Origin, false)?;
    assert!(source.result(a)? == Some(finding()));
    for row in [source.entry(a)?, target.entry(b)?] {
        assert!(!serde_json::to_string(row)?.contains("One date differs"));
        assert_eq!(row.charged(), 96);
        assert_eq!(row.reserved_tokens(), 1200);
        let value = accounting(row, &row.owner)?;
        assert_eq!(value["used"], json!({"tokens": 1200, "wall_secs": 7}));
        assert_eq!(value["reserved_tokens"], json!(1200));
    }
    Ok(())
}

#[test]
fn unknown_or_excessive_use_ends_as_a_failure_with_the_full_charge() -> TestResult {
    let accept = accept("")?;
    for (result, tokens) in [(None, None), (Some(finding()), Some(4001))] {
        let temp = tempfile::tempdir()?;
        let grant = work_grant()?;
        let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
        let index = approve(&mut journal, &grant, Side::Recipient)?;
        offer(&mut journal, index, Some(&accept))?;
        let claim = work::begin(&mut journal, index, &|| true)?.ok_or("claim")?;
        let failed = work::settle(&mut journal, index, &claim, result, tokens, 7, &|| true)?;
        assert!(matches!(failed.status, State::Failed { .. }) && failed.output.is_none());
        let row = journal.entry(index)?;
        assert_eq!(row.reserved_tokens(), 4000);
        assert_eq!(use_value(row), json!({"tokens": tokens, "wall_secs": 7}));
        let job = JobStore::new(&journal.root).get(&row.ticket.work_id)?;
        assert_eq!(job.job.usage.tokens, tokens.unwrap_or(4000));
        assert_eq!(offer(&mut journal, index, Some(&accept))?, failed);
    }
    Ok(())
}

#[test]
fn delegated_work_needs_its_parent_and_shares_the_budget_of_it() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut parent = work_grant()?;
    parent.limits.as_mut().ok_or("limits")?.depth = 1;
    let mut child = parent.clone();
    child.request.team_id = "onward".into();
    child.request.issuer = party("second", 2)?;
    child.request.recipient = party("third", 3)?;
    child.source = parent.destination.identity.clone();
    child.destination.identity = Endpoint {
        node: NodeId::from_str("third-service"),
        key_fingerprint: ContentDigest::of(b"third-key"),
    };
    child.team_bytes = NonZeroU64::new(192).ok_or("pool")?;
    child.request.work.as_mut().ok_or("work")?.max_tokens =
        NonZeroU64::new(2000).ok_or("tokens")?;
    let limits = child.limits.as_mut().ok_or("limits")?;
    limits.depth = 0;
    limits.ancestry = vec![parent.as_ancestor()?];
    child.validate()?;
    let mut twin = child.clone();
    twin.request.occurrence = NonZeroU64::new(2).ok_or("occurrence")?;

    let lone = temp.path().join("lone");
    let mut journal = open(&lone, &child, Side::Origin, true)?;
    assert!(approve(&mut journal, &child, Side::Origin).is_err());
    drop(journal);

    let owner = temp.path().join("owner");
    let mut journal = open(&owner, &parent, Side::Recipient, true)?;
    let from = approve(&mut journal, &parent, Side::Recipient)?;
    let first = approve(&mut journal, &child, Side::Origin)?;
    let second = approve(&mut journal, &twin, Side::Origin)?;
    assert!(matches!(
        journal.prepare(first, Action::Admit, &|| true),
        Err(TeamError::Denied)
    ));
    offer(&mut journal, from, Some(&accept("")?))?;
    let claim = work::begin(&mut journal, from, &|| true)?.ok_or("claim")?;
    work::settle(
        &mut journal,
        from,
        &claim,
        Some(finding()),
        Some(1000),
        1,
        &|| true,
    )?;
    journal.prepare(first, Action::Admit, &|| true)?;
    // 1000 and 2000 are taken, so another 2000 exceed the 4000 of the parent.
    assert!(matches!(
        journal.prepare(second, Action::Admit, &|| true),
        Err(TeamError::Budget)
    ));
    drop(journal);
    let journal = open(&owner, &parent, Side::Recipient, false)?;
    assert_eq!(journal.entry(first)?.reserved_tokens(), 2000);
    assert_eq!(journal.entry(second)?.reserved_tokens(), 0);

    // The same assistant cannot come up twice.
    let mut cycle = child;
    cycle.request.recipient = party("first", 1)?;
    cycle.destination.identity = parent.source.clone();
    assert!(matches!(cycle.validate(), Err(TeamError::Denied)));
    Ok(())
}

#[test]
fn an_entry_from_before_model_work_still_loads() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = grant()?;
    let mut journal = open(temp.path(), &grant, Side::Recipient, true)?;
    let index = approve(&mut journal, &grant, Side::Recipient)?;
    let placement = run(&mut journal, index, Action::Admit)?
        .status
        .placement()
        .ok_or("lease")?;
    let failed = State::Failed {
        placement,
        used: None,
    };
    journal.entry_mut(index)?.receipt = Some(Receipt::new(grant.ticket()?, failed)?);
    let mut value = serde_json::to_value(journal.entry(index)?)?;
    let text = value.to_string();
    for key in [
        "\"limits\"",
        "\"work\"",
        "\"used\"",
        "\"output\"",
        "\"goal\"",
        "\"handover\"",
    ] {
        assert!(!text.contains(key), "{key}");
    }
    let fields = value.as_object_mut().ok_or("entry")?;
    fields.remove("execution_requested");
    fields.remove("awaiting_receipt");
    let old: Entry = serde_json::from_value(value)?;
    assert!(old.grant == grant && old.status() == failed);
    assert_eq!(old.charged(), 64);
    Ok(())
}

/// The goal of [`goal_grant`], as its store has it.
fn goal() -> Goal {
    Goal {
        id: GoalId::new("one-date"),
        revision: 3,
        statement: " Compare both notes.\n".into(),
        non_goals: Vec::new(),
        invariants: Vec::new(),
        acceptance_criteria: vec![Criterion {
            description: "Dates agree".into(),
            verification: Vec::new(),
        }],
        constraints: Vec::new(),
        open_questions: Vec::new(),
        status: GoalStatus::Active,
        plan_id: None,
        plan_revision: None,
        evidence: Vec::new(),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        updated_at: time::OffsetDateTime::UNIX_EPOCH,
        tenant: None,
    }
}

fn goal_grant() -> TestResult<Grant> {
    let mut grant = work_grant()?;
    grant.goal = Some(goal().id);
    grant.request.plan_id = PlanId::parse(GOAL_PLAN)?;
    grant.request.step = TaskId::new(GOAL_STEP);
    grant.request.plan_revision = RevisionId::new(3);
    grant.request.work.as_mut().ok_or("work")?.brief =
        "Compare both notes. Name each difference.".into();
    Ok(grant)
}

#[test]
fn only_an_analysis_or_review_names_exactly_one_goal() -> TestResult {
    let approved = goal_grant()?;
    approved.validate()?;
    let mut text = approved.clone();
    text.purpose = Purpose::TextReviewV1;
    text.request.work = None;
    text.limits = None;
    let mut plan = approved.clone();
    plan.request.plan_id = PlanId::parse("release")?;
    let mut step = approved.clone();
    step.request.step = TaskId::new("evidence");
    let mut unlabelled = approved.clone();
    unlabelled.goal = Some(GoalId::new("../one"));
    let mut unborn = approved.clone();
    unborn.request.plan_revision = RevisionId::new(0);
    for refused in [text, plan, step, unlabelled, unborn] {
        assert!(matches!(refused.validate(), Err(TeamError::Denied)));
    }

    let mut other = approved.clone();
    other.goal = Some(GoalId::new("another"));
    assert_ne!(other.logical_key()?, approved.logical_key()?);
    let mut unnamed = approved.clone();
    unnamed.goal = None;
    assert_ne!(unnamed.logical_key()?, approved.logical_key()?);
    // A newer revision is the same occurrence, but no longer the same request.
    let mut newer = approved.clone();
    newer.request.plan_revision = RevisionId::new(4);
    assert_eq!(newer.logical_key()?, approved.logical_key()?);
    assert_ne!(newer.ticket()?.operation, approved.ticket()?.operation);
    let value = serde_json::to_value(&approved)?;
    assert_eq!(value["goal"], json!("one-date"));
    assert!(serde_json::from_value::<Grant>(value)? == approved);
    Ok(())
}

#[test]
fn a_goal_is_handed_over_only_as_it_was_approved() -> TestResult {
    let grant = goal_grant()?;
    for starting in [true, false] {
        grant.check_goal(&goal(), starting)?;
        assert!(work_grant()?.check_goal(&goal(), starting).is_err());
    }
    let mut owned = goal();
    owned.tenant = Some(TenantId::from_str("tenant"));
    grant.check_goal(&owned, true)?;

    // Evidence raises the revision while the work is under way.
    let mut newer = goal();
    newer.revision = 4;
    let mut achieved = goal();
    achieved.status = GoalStatus::Achieved;
    let mut draft = goal();
    draft.status = GoalStatus::Draft;
    for later in [newer, achieved, draft] {
        assert!(grant.check_goal(&later, true).is_err());
        grant.check_goal(&later, false)?;
    }

    let mut foreign = goal();
    foreign.tenant = Some(TenantId::from_str("another"));
    let mut renamed = goal();
    renamed.id = GoalId::new("another");
    let mut abandoned = goal();
    abandoned.status = GoalStatus::Abandoned;
    let mut superseded = goal();
    superseded.status = GoalStatus::Superseded;
    let mut changed = goal();
    changed.statement = "Compare all notes.".into();
    let mut empty = goal();
    empty.statement = " ".into();
    let mut more = goal();
    more.acceptance_criteria.push(Criterion {
        description: "Names agree".into(),
        verification: Vec::new(),
    });
    let mut fewer = goal();
    fewer.acceptance_criteria.clear();
    for refused in [
        foreign, renamed, abandoned, superseded, changed, empty, more, fewer,
    ] {
        for starting in [true, false] {
            assert!(matches!(
                grant.check_goal(&refused, starting),
                Err(TeamError::Denied)
            ));
        }
    }
    Ok(())
}

#[test]
fn an_unknown_outcome_is_looked_up_and_never_sent_again() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = work_grant()?;
    let deadline = grant.work().ok_or("work")?.deadline;
    let now = Timestamp::now();
    let mut journal = open(temp.path(), &grant, Side::Origin, true)?;
    let index = approve(&mut journal, &grant, Side::Origin)?;
    let ticket = grant.ticket()?;
    let placement = Placement {
        lease_epoch: NonZeroU64::MIN,
        lease_commitment: ContentDigest::of(b"lease"),
        expires_at: deadline,
    };
    let used = WorkUse {
        tokens: None,
        wall_secs: 1,
    };
    let request = Some(Next::Request);
    let lookup = Some(Next::Reconcile);
    // Now, now with a nudge, and after the deadline.
    for (status, expected) in [
        (State::Unseen, [request, request, None]),
        (State::Waiting, [request, request, None]),
        (State::Reserved, [lookup, request, lookup]),
        (State::Running { placement }, [lookup; 3]),
        (State::Uncertain { placement }, [lookup; 3]),
        (State::CancelledBeforeAdmission, [None; 3]),
        (
            State::Cancelled {
                placement: None,
                started: false,
            },
            [None; 3],
        ),
        (
            State::Failed {
                placement,
                used: Some(used),
            },
            [None; 3],
        ),
        (
            State::Declined {
                reason: DeclineReason::NoModel,
            },
            [None; 3],
        ),
        (
            State::Completed {
                placement,
                result: ContentDigest::of(b"result"),
                bytes: 1,
                used,
            },
            [None; 3],
        ),
    ] {
        let row = journal.entry_mut(index)?;
        row.receipt = Some(Receipt::new(ticket.clone(), status)?);
        for ((time, nudge), expected) in [(now, false), (now, true), (deadline, true)]
            .into_iter()
            .zip(expected)
        {
            row.awaiting_receipt = None;
            row.cancel_requested = false;
            assert_eq!(next(row, time, nudge), expected, "{status:?}");
            let open = !status.terminal();
            row.awaiting_receipt = Some(Action::Admit);
            assert_eq!(next(row, time, nudge), lookup.filter(|_| open));
            row.awaiting_receipt = Some(Action::Cancel);
            row.cancel_requested = true;
            let cancel = Some(Next::Cancel).filter(|_| open);
            assert_eq!(next(row, time, nudge), cancel);
            row.revoked = true;
            assert_eq!(next(row, time, nudge), None);
            row.revoked = false;
        }
    }
    let row = journal.entry_mut(index)?;
    row.receipt = None;
    row.cancel_requested = false;
    row.awaiting_receipt = None;
    assert_eq!(next(row, now, false), request);
    row.side = Side::Recipient;
    assert_eq!(next(row, now, false), None);
    row.side = Side::Origin;
    row.grant = self::grant()?;
    assert_eq!(next(row, now, false), None);
    Ok(())
}

#[test]
fn a_lost_reply_is_looked_up_and_a_late_copy_starts_nothing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let grant = goal_grant()?;
    let accept = accept("")?;
    let origin = temp.path().join("origin");
    let now = Timestamp::now();
    let mut source = open(&origin, &grant, Side::Origin, true)?;
    let a = approve(&mut source, &grant, Side::Origin)?;
    assert!(source.hand_over(a, Path::new("project"), &|| true).is_err());
    drop(source);
    let mut source = open(&origin, &grant, Side::Origin, false)?;
    assert!(source.hand_over(a, temp.path(), &|| true)?);
    assert!(!source.hand_over(a, &origin, &|| true)?);
    let row = source.entry(a)?;
    let marker = row.handover.as_ref().ok_or("marker")?;
    assert_eq!(marker.root, temp.path());
    // The marker alone neither reserves nor claims that something was sent.
    assert!(!row.reserved && row.awaiting_receipt.is_none() && row.charged() == 0);
    assert_eq!(next(row, now, false), Some(Next::Request));

    source.prepare(a, Action::Admit, &|| true)?;
    drop(source);
    let mut source = open(&origin, &grant, Side::Origin, false)?;
    assert_eq!(next(source.entry(a)?, now, true), Some(Next::Reconcile));
    assert!(source.prepare(a, Action::Admit, &|| true).is_err());

    let mut target = open(
        &temp.path().join("recipient"),
        &grant,
        Side::Recipient,
        true,
    )?;
    let b = approve(&mut target, &grant, Side::Recipient)?;
    let unseen = run(&mut target, b, Action::Inspect)?;
    assert_eq!(unseen.status, State::Unseen);
    source.record(a, unseen, &|| true)?;
    // Unseen refunds nothing.
    assert_eq!(source.entry(a)?.charged(), 96);
    assert_eq!(next(source.entry(a)?, now, false), Some(Next::Request));
    source.prepare(a, Action::Admit, &|| true)?;
    let first = offer(&mut target, b, Some(&accept))?;
    assert_eq!(first.status, State::Reserved);
    // The first copy arrives after the second one.
    assert_eq!(offer(&mut target, b, Some(&accept))?, first);
    assert_eq!(job_count(&target)?, 1);
    source.record(a, first, &|| true)?;
    assert_eq!(next(source.entry(a)?, now, false), Some(Next::Reconcile));
    Ok(())
}

#[test]
fn a_stop_reports_what_the_other_gateway_answered() -> TestResult {
    let accept = accept("")?;
    for finished in [true, false] {
        let temp = tempfile::tempdir()?;
        let grant = work_grant()?;
        let issuer = &grant.request.issuer.instance.key;
        let work = grant.ticket()?.work_id;
        let origin = temp.path().join("origin");
        let can_stop = || stoppable(&origin, issuer, &work);
        let outcome = || stop_outcome(&origin, issuer, &work);
        let mut source = open(&origin, &grant, Side::Origin, true)?;
        let a = approve(&mut source, &grant, Side::Origin)?;
        assert_eq!(can_stop()?, None);
        source.prepare(a, Action::Admit, &|| true)?;
        assert_eq!(can_stop()?, Some(false));
        let mut target = open(
            &temp.path().join("recipient"),
            &grant,
            Side::Recipient,
            true,
        )?;
        let b = approve(&mut target, &grant, Side::Recipient)?;
        source.record(a, offer(&mut target, b, Some(&accept))?, &|| true)?;
        assert_eq!(can_stop()?, Some(false));
        assert_eq!(outcome()?, AssistantWorkOutcome::Unconfirmed);
        let mut other = issuer.clone();
        other.instance_id = AssistantInstanceId::parse("third")?;
        assert_eq!(stoppable(&origin, &other, &work)?, None);

        if finished {
            let claim = work::begin(&mut target, b, &|| true)?.ok_or("claim")?;
            source.record(a, run(&mut target, b, Action::Inspect)?, &|| true)?;
            assert_eq!(can_stop()?, Some(true));
            work::settle(
                &mut target,
                b,
                &claim,
                Some(finding()),
                Some(10),
                1,
                &|| true,
            )?;
        }
        source.prepare(a, Action::Cancel, &|| true)?;
        // Without an answer this is a request and no stop.
        assert_eq!(outcome()?, AssistantWorkOutcome::Requested);
        assert_eq!(can_stop()?, None);
        source.record(a, run(&mut target, b, Action::Cancel)?, &|| true)?;
        if finished {
            assert_eq!(outcome()?, AssistantWorkOutcome::AlreadyTerminal);
            assert!(source.result(a)? == Some(finding()));
        } else {
            assert_eq!(outcome()?, AssistantWorkOutcome::Cancelled);
            assert_eq!(source.entry(a)?.charged(), 0);
        }
        assert_eq!(next(source.entry(a)?, Timestamp::now(), true), None);
        assert!(source.hand_over(a, temp.path(), &|| true).is_err());
    }
    Ok(())
}

#[test]
fn only_the_origin_of_model_work_hands_it_over() -> TestResult {
    let temp = tempfile::tempdir()?;
    let handover = || Handover {
        root: temp.path().to_owned(),
        requested_at: Timestamp::now(),
    };
    for (name, grant, side) in [
        ("recipient", work_grant()?, Side::Recipient),
        ("text", grant()?, Side::Origin),
    ] {
        let mut journal = open(&temp.path().join(name), &grant, side, true)?;
        let index = approve(&mut journal, &grant, side)?;
        assert!(matches!(
            journal.hand_over(index, temp.path(), &|| true),
            Err(TeamError::Denied)
        ));
        assert!(journal.entry(index)?.handover.is_none());
        journal.entry_mut(index)?.handover = Some(handover());
        assert!(matches!(
            journal.save(&|| true),
            Err(TeamError::InvalidLedger)
        ));
    }

    let mut grant = work_grant()?;
    grant.allow_origin_cancel = false;
    let path = temp.path().join("fixed");
    let mut journal = open(&path, &grant, Side::Origin, true)?;
    let index = approve(&mut journal, &grant, Side::Origin)?;
    journal.prepare(index, Action::Admit, &|| true)?;
    let issuer = &grant.request.issuer.instance.key;
    let work = grant.ticket()?.work_id;
    assert_eq!(stoppable(&path, issuer, &work)?, None);
    journal.entry_mut(index)?.revoked = true;
    assert!(journal.hand_over(index, temp.path(), &|| true).is_err());
    Ok(())
}
