//! Read a bounded set of exact, checkpointed peer receipts under the same
//! local owner and delegation as the peer command. Never dispatch or settle.
//! The activity list reads the same records without a lock.
use std::{num::NonZeroU64, path::Path};

use harw_core::admission::IDEMPOTENT_WORK_ID_PREFIX;
use harw_protocol::{
    internal_probe::peer_work::WorkUse,
    uia::{
        AssistantContributionKind, AssistantInstanceKey, AssistantInstanceRef,
        AssistantJobState as Activity, AssistantWorkUsage,
    },
};
use harw_session_host::HostError;
use harw_session_store::JobStore;
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    Entry, Journal, Local, Operation, Owner, Side, State, Target, TeamError, TeamResult, jobs,
    journal::{Ledger, owner_root, stored},
};

// The caller holds policy, membership, epoch and catalog for the full selection.
pub(crate) fn with_receipts<T>(
    home: &Path,
    target: &Target,
    epoch: NonZeroU64,
    selected: &[WorkId],
    read: impl FnOnce(&[(WorkId, Value)]) -> Result<T, HostError>,
) -> Result<T, HostError> {
    Owner::new(home, target, epoch).with_delegation(|owner| {
        if !owner.live() {
            return Err(HostError::Revoked);
        }
        let journal = Journal::open(target, false).map_err(|_| HostError::Revoked)?;
        let mut receipts = Vec::new();
        let mut expiry = Timestamp::MAX;
        for id in selected
            .iter()
            .filter(|id| id.as_str().starts_with(IDEMPOTENT_WORK_ID_PREFIX))
        {
            let row = journal.for_work(id).map_err(|_| HostError::Revoked)?;
            owner.check(row, false).map_err(|_| HostError::Revoked)?;
            let local = Local {
                home,
                target,
                grant: &row.grant,
                command: &Operation::Receipt { side: row.side },
            };
            let value = local
                .with_plan(false, || summary(&journal, row))
                .map_err(|_| HostError::Revoked)?;
            receipts.push((id.clone(), value));
            expiry = expiry.min(row.grant.expires_at);
        }
        let output = read(&receipts)?;
        if receipts.is_empty() || Timestamp::now() >= expiry || !owner.live() {
            return Err(HostError::Revoked);
        }
        Ok(output)
    })
}

pub(super) fn summary(journal: &Journal, row: &Entry) -> TeamResult<Value> {
    let receipt = row.receipt.as_ref().ok_or(TeamError::Denied)?;
    let (kind, job) = match row.side {
        Side::Origin => ("peer_origin_receipt", None),
        Side::Recipient => ("peer_recipient_receipt", jobs::receipt_job(journal, row)?),
    };
    let state = activity(row, receipt.status).ok_or(TeamError::Denied)?;
    Ok(json!({
        "kind": kind, "state": state,
        "revision": job.as_ref().map(|j| j.revision),
        "updated_at": job.as_ref().map(|j| j.job.updated_at),
    }))
}

/// None if no request is known. The origin never receives the recipient's
/// JobStore revision or clock. An unresolved mutation or expired lease cannot
/// attest ongoing work.
fn activity(row: &Entry, status: State) -> Option<Activity> {
    Some(match status {
        State::Unseen => return None,
        _ if row.awaiting_receipt.is_some() || (row.cancel_requested && !status.terminal()) => {
            Activity::OutcomeUnknown
        }
        State::Waiting => Activity::Pending,
        State::Reserved => Activity::Ready,
        State::Placed { placement } | State::Running { placement }
            if Timestamp::now() < placement.expires_at =>
        {
            Activity::Running
        }
        State::Uncertain { .. } | State::Placed { .. } | State::Running { .. } => {
            Activity::OutcomeUnknown
        }
        State::Cancelled { .. } | State::CancelledBeforeAdmission | State::Declined { .. } => {
            Activity::Cancelled
        }
        State::Failed { .. } => Activity::Failed,
        State::Reviewed { .. } | State::Completed { .. } => Activity::Completed,
    })
}

/// One recorded request between two assistants, without its text.
pub(crate) struct PeerWork {
    pub(crate) work: WorkId,
    pub(crate) state: Activity,
    /// A local step number. The revision of the other host is not known.
    pub(crate) revision: u64,
    /// None if the time was not recorded.
    pub(crate) updated_at: Option<Timestamp>,
    pub(crate) attempt: Option<u32>,
    /// The listed assistant carries it out for the other one.
    pub(crate) received: bool,
    pub(crate) issuer: AssistantInstanceRef,
    pub(crate) recipient: AssistantInstanceRef,
    /// None is the text review, which calls no model.
    pub(crate) kind: Option<AssistantContributionKind>,
    pub(crate) budget: AssistantWorkUsage,
    /// None if nothing is known, which is distinct from zero.
    pub(crate) usage: Option<AssistantWorkUsage>,
    /// The accepted request that this assistant delegated further.
    pub(crate) parent: Option<WorkId>,
    pub(crate) result: Option<ContentDigest>,
}

/// Everything that this assistant asked for or was asked for. The caller has
/// already proven the grant. Takes no lock, creates no file and settles
/// nothing. The second value is true if a record could not be read.
pub(crate) fn recorded(
    remote: &Path,
    instance: &AssistantInstanceKey,
) -> Result<(Vec<PeerWork>, bool), HostError> {
    let revoked = |_: TeamError| HostError::Revoked;
    let Some(ledger) = stored(remote, &instance.scope).map_err(revoked)? else {
        return Ok((Vec::new(), false));
    };
    let jobs = JobStore::new(&owner_root(remote, &instance.scope).map_err(revoked)?);
    let mut found = Vec::new();
    let mut damaged = false;
    for row in &ledger.entries {
        if row.grant.party(row.side).instance.key != *instance {
            continue;
        }
        match observed(&ledger, row, &jobs, instance) {
            Ok(Some(work)) => found.push(work),
            Ok(None) => {}
            Err(_) => damaged = true,
        }
    }
    Ok((found, damaged))
}

/// None for a grant that was never used.
fn observed(
    ledger: &Ledger,
    row: &Entry,
    jobs: &JobStore,
    instance: &AssistantInstanceKey,
) -> TeamResult<Option<PeerWork>> {
    // Only the recipient has a job. The origin knows no more than its receipt.
    let job = match row.side {
        Side::Origin => None,
        Side::Recipient => jobs::latest(jobs, row)?,
    };
    let (receipt, updated_at) = match &job {
        Some(job) => (Some(jobs::project(row, job)?), Some(job.job.updated_at)),
        None => (row.receipt.clone(), row.changed_at),
    };
    let status = receipt
        .as_ref()
        .map_or(State::Unseen, |receipt| receipt.status);
    let state = match activity(row, status) {
        Some(state) => state,
        None if row.awaiting_receipt.is_none() && !row.reserved => return Ok(None),
        // The request may have been sent, and nobody confirmed it.
        None => Activity::OutcomeUnknown,
    };
    let grant = &row.grant;
    let spec = grant.work();
    Ok(Some(PeerWork {
        work: row.ticket.work_id.clone(),
        state,
        revision: step(status),
        updated_at,
        attempt: status.placement().map(|_| row.ticket.attempt.get()),
        received: row.side == Side::Recipient,
        issuer: grant.request.issuer.instance.clone(),
        recipient: grant.request.recipient.instance.clone(),
        kind: spec.map(|spec| spec.kind),
        budget: spec.map_or_else(AssistantWorkUsage::default, |spec| AssistantWorkUsage {
            tokens: Some(spec.max_tokens.get()),
            cost_micro_usd: grant
                .limits
                .as_ref()
                .and_then(|limits| limits.max_cost_micro_usd)
                .map(NonZeroU64::get),
            wall_seconds: Some(u64::from(spec.wall_secs.get())),
            web_requests: None,
        }),
        usage: used(row, status).map(|used| AssistantWorkUsage {
            tokens: used.tokens,
            wall_seconds: Some(used.wall_secs),
            ..AssistantWorkUsage::default()
        }),
        parent: grant
            .ancestry()
            .last()
            .and_then(|step| ledger.parent(step))
            .filter(|parent| parent.grant.party(parent.side).instance.key == *instance)
            .map(|parent| parent.ticket.work_id.clone()),
        result: match status {
            State::Completed { result, .. } => Some(result),
            State::Reviewed { .. } => receipt.map(|receipt| receipt.digest),
            _ => None,
        },
    }))
}

/// As [`Entry::used`], but for a status that the journal may not know yet.
fn used(row: &Entry, status: State) -> Option<WorkUse> {
    row.grant.work()?;
    match status {
        State::Completed { used, .. } => Some(used),
        State::Failed { used, .. } => used,
        State::CancelledBeforeAdmission
        | State::Cancelled { started: false, .. }
        | State::Declined { .. } => Some(WorkUse {
            tokens: Some(0),
            wall_secs: 0,
        }),
        _ => None,
    }
}

const fn step(status: State) -> u64 {
    match status {
        State::Unseen => 1,
        State::Waiting => 2,
        State::Reserved => 3,
        State::Placed { .. } | State::Running { .. } => 4,
        State::Uncertain { .. } => 5,
        State::CancelledBeforeAdmission
        | State::Cancelled { .. }
        | State::Failed { .. }
        | State::Reviewed { .. }
        | State::Declined { .. }
        | State::Completed { .. } => 6,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt as _};

    use harw_plan::{PlanId, RevisionId, TaskId};
    use harw_plan_bridge::team_contribution::{
        ApprovedArtifact, ContributionRequest, ContributionSpec, ReturnSchema, TeamPeer,
    };
    use harw_protocol::{
        internal_probe::peer_work::{
            Action, DeclineReason, EgressTarget, PeerEgress, Placement, Receipt,
        },
        uia::{AssistantInstanceId, AssistantScope, CoordinatorRef},
    };
    use harw_types::{DeviceId, NodeId, TenantId};
    use jiff::SignedDuration;

    use super::super::{
        Destination, Endpoint,
        grant::{Grant, Purpose, WorkLimits},
        journal::Binding,
    };
    use super::*;
    use crate::personal_uia_provision::open_private;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const TEXT: &[u8] = b"private line\n";

    fn party(name: &str, key: u8) -> TestResult<TeamPeer> {
        let node = NodeId::try_from_str(format!("coordinator-{name}"))?;
        Ok(TeamPeer {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [key; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "owner".into(),
                    },
                    instance_id: AssistantInstanceId::parse(name)?,
                },
                coordinator: CoordinatorRef {
                    node,
                    key_fingerprint: [key; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            config_revision: NonZeroU64::MIN,
        })
    }

    fn endpoint(name: &str) -> TestResult<Endpoint> {
        Ok(Endpoint {
            node: NodeId::try_from_str(name)?,
            key_fingerprint: ContentDigest::of(name.as_bytes()),
        })
    }

    fn review() -> TestResult<Grant> {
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
            source: endpoint("first-service")?,
            destination: Destination {
                identity: endpoint("second-service")?,
                service: "test-internal".into(),
                locator_generation: NonZeroU64::MIN,
                locator_digest: ContentDigest::of(b"locator"),
            },
            recipient_grant_revision: NonZeroU64::MIN,
            expires_at: Timestamp::now().checked_add(SignedDuration::from_secs(600))?,
            team_bytes: NonZeroU64::new(64).ok_or("team bytes")?,
            team_parallel: NonZeroU32::MIN,
            allow_origin_cancel: true,
            limits: None,
            goal: None,
        })
    }

    fn analysis() -> TestResult<Grant> {
        let mut grant = review()?;
        grant.purpose = Purpose::AssistantWorkV1;
        grant.request.work = Some(Box::new(ContributionSpec {
            request_id: "request-1".into(),
            kind: AssistantContributionKind::Analysis,
            return_schema: ReturnSchema::FindingsV1,
            brief: "Secret brief".into(),
            criteria: Vec::new(),
            dependencies: Vec::new(),
            artifacts: Vec::new(),
            max_tokens: NonZeroU64::new(4000).ok_or("tokens")?,
            wall_secs: NonZeroU32::new(60).ok_or("wall")?,
            deadline: grant.expires_at,
        }));
        grant.limits = Some(WorkLimits {
            egress: PeerEgress {
                to: EgressTarget::RecipientModel,
                max_bytes: NonZeroU64::new(1000).ok_or("egress")?,
            },
            max_cost_micro_usd: NonZeroU64::new(5),
            depth: 0,
            ancestry: Vec::new(),
        });
        Ok(grant)
    }

    fn approved(path: &Path, grant: &Grant, side: Side) -> TestResult<(Journal, usize)> {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        let scope = &grant.party(side).instance.key.scope;
        let mut journal = Journal::at(&open_private(path)?, path, scope, true)?;
        let source = journal.root.join("shared.txt");
        fs::write(&source, TEXT)?;
        let owner = Binding {
            device: DeviceId::try_from_str("owner-device")?,
            membership_revision: 1,
            device_key: [9; 32],
        };
        let index = journal.authorize(grant.clone(), side, owner, &[source], &|| true)?;
        Ok((journal, index))
    }

    fn only(path: &Path, instance: &AssistantInstanceKey) -> TestResult<Option<PeerWork>> {
        let (mut rows, damaged) = recorded(path, instance)?;
        assert!(!damaged && rows.len() <= 1);
        Ok(rows.pop())
    }

    #[test]
    fn a_text_review_is_listed_on_both_sides_once_it_was_requested() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (origin, recipient) = (temp.path().join("origin"), temp.path().join("recipient"));
        let grant = review()?;
        let issuer = &grant.request.issuer.instance.key;
        let receiver = &grant.request.recipient.instance.key;
        fs::create_dir(&origin)?;
        fs::set_permissions(&origin, fs::Permissions::from_mode(0o700))?;
        assert!(only(&origin, issuer)?.is_none());
        let (mut source, a) = approved(&origin, &grant, Side::Origin)?;
        // An unused grant is no work, even while the journal is locked.
        assert!(only(&origin, issuer)?.is_none());

        source.prepare(a, Action::Admit, &|| true)?;
        let sent = only(&origin, issuer)?.ok_or("sent")?;
        assert_eq!((sent.state, sent.revision), (Activity::OutcomeUnknown, 1));
        assert!(!sent.received && sent.updated_at.is_some() && sent.attempt.is_none());
        assert!(sent.kind.is_none() && sent.usage.is_none() && sent.result.is_none());
        assert_eq!(sent.budget, AssistantWorkUsage::default());

        let (mut target, b) = approved(&recipient, &grant, Side::Recipient)?;
        assert!(only(&recipient, receiver)?.is_none());
        let admitted = jobs::handle(&mut target, b, Action::Admit, None, &|| true)?;
        source.record(a, admitted.clone(), &|| true)?;
        for (path, key) in [(&origin, issuer), (&recipient, receiver)] {
            let running = only(path, key)?.ok_or("running")?;
            assert_eq!((running.state, running.revision), (Activity::Running, 4));
            assert_eq!(running.attempt, Some(1));
        }
        let placement = admitted.status.placement().ok_or("lease")?;
        source.prepare(a, Action::Execute { placement }, &|| true)?;
        let done = jobs::handle(&mut target, b, Action::Execute { placement }, None, &|| {
            true
        })?;
        source.record(a, done.clone(), &|| true)?;
        for (path, key) in [(&origin, issuer), (&recipient, receiver)] {
            let row = only(path, key)?.ok_or("done")?;
            assert_eq!((row.state, row.revision), (Activity::Completed, 6));
            assert_eq!(row.result, Some(done.digest));
            assert_eq!(row.received, key == receiver);
            // A review measures no use, which is not the same as zero.
            assert!(row.usage.is_none());
        }

        let mut third = issuer.clone();
        third.instance_id = AssistantInstanceId::parse("third")?;
        assert!(only(&origin, &third)?.is_none());
        Ok(())
    }

    #[test]
    fn declined_work_used_nothing_and_unknown_use_stays_unknown() -> TestResult {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("origin");
        let grant = analysis()?;
        let issuer = &grant.request.issuer.instance.key;
        let (mut journal, index) = approved(&path, &grant, Side::Origin)?;
        journal.prepare(index, Action::Admit, &|| true)?;
        let ticket = grant.ticket()?;
        journal.record(
            index,
            Receipt::new(ticket.clone(), State::Waiting)?,
            &|| true,
        )?;
        let waiting = only(&path, issuer)?.ok_or("waiting")?;
        assert_eq!((waiting.state, waiting.revision), (Activity::Pending, 2));
        assert_eq!(waiting.kind, Some(AssistantContributionKind::Analysis));
        assert!(waiting.usage.is_none() && waiting.parent.is_none());
        assert_eq!(
            waiting.budget,
            AssistantWorkUsage {
                tokens: Some(4000),
                cost_micro_usd: Some(5),
                wall_seconds: Some(60),
                web_requests: None,
            }
        );
        let reason = DeclineReason::NoModel;
        let declined = Receipt::new(ticket, State::Declined { reason })?;
        journal.record(index, declined, &|| true)?;
        let row = only(&path, issuer)?.ok_or("declined")?;
        assert_eq!((row.state, row.revision), (Activity::Cancelled, 6));
        assert_eq!(row.usage.and_then(|usage| usage.tokens), Some(0));

        let entry = journal.entry(index)?;
        let placement = Placement {
            lease_epoch: NonZeroU64::MIN,
            lease_commitment: ContentDigest::of(b"lease"),
            expires_at: grant.expires_at,
        };
        for tokens in [None, Some(0)] {
            let status = State::Failed {
                placement,
                used: Some(WorkUse {
                    tokens,
                    wall_secs: 7,
                }),
            };
            let found = used(entry, status).ok_or("used")?;
            assert_eq!((found.tokens, found.wall_secs), (tokens, 7));
        }
        assert!(used(entry, State::Uncertain { placement }).is_none());
        Ok(())
    }

    #[test]
    fn a_damaged_ledger_is_an_error_and_not_an_empty_list() -> TestResult {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("origin");
        let grant = review()?;
        let issuer = &grant.request.issuer.instance.key;
        let (journal, _) = approved(&path, &grant, Side::Origin)?;
        let file = journal.root.join("peer").join("reservations.json");
        drop(journal);
        let mut bytes = fs::read(&file)?;
        bytes.push(b' ');
        fs::write(&file, bytes)?;
        assert!(matches!(recorded(&path, issuer), Err(HostError::Revoked)));
        Ok(())
    }
}
