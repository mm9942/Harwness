//! Rows for contributions between the owner's assistants and for work with
//! assistants on other gateways. Both parties list the same work, each under
//! its own handle. Only recorded facts are read. No brief, criterion, artifact
//! name or result text leaves this module, and nothing is settled here.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

use harw_plan_bridge::team_contribution::{
    ContributionApproval, ContributionStatus, TeamContributionRow,
};
use harw_protocol::uia::{
    AssistantContributionKind, AssistantInstanceKey, AssistantInstanceRef,
    AssistantWorkCause as Cause, AssistantWorkGap as Gap, AssistantWorkKind as Kind,
    AssistantWorkRow, AssistantWorkState as State, AssistantWorkUsage,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;

use super::Visit;
#[cfg(feature = "onion-internal-probe")]
use crate::personal_uia_team::peer;
use crate::{
    personal_uia_capabilities::activity::list::{Collected, WorkItem, WorkTarget, add_gap},
    personal_uia_grant::require_delegate_owner,
    personal_uia_team::groups,
};

/// More rows are reported as a gap, never cut silently.
const MAX_ROWS: usize = 1024;

/// What the records say about one row beyond its state. An absent part is not
/// known.
#[derive(Clone)]
pub(super) struct Facts {
    /// The party that carries the work out.
    pub(super) recipient: AssistantInstanceRef,
    /// The party that asked for it.
    pub(super) issuer: AssistantInstanceRef,
    pub(super) purpose: &'static str,
    pub(super) budget: Option<AssistantWorkUsage>,
    pub(super) usage: Option<AssistantWorkUsage>,
    pub(super) result: Option<ContentDigest>,
    pub(super) parent: Option<WorkTarget>,
}

/// By handle.
pub(super) type FactsByWork = HashMap<String, Facts>;

pub(super) struct Recorded<'a> {
    instance: &'a AssistantInstanceKey,
    rows: Vec<(WorkItem, Facts)>,
    gaps: Vec<Gap>,
}

/// None if nothing at all is known.
fn known(usage: AssistantWorkUsage) -> Option<AssistantWorkUsage> {
    (usage != AssistantWorkUsage::default()).then_some(usage)
}

/// The word on the wire. It never depends on the text of a request.
const fn purpose(kind: AssistantContributionKind) -> &'static str {
    match kind {
        AssistantContributionKind::VerifyArtifact => "verify_artifact",
        AssistantContributionKind::Analysis => "analysis",
        AssistantContributionKind::Review => "review",
    }
}

/// None for a request that was never admitted.
fn state(row: &TeamContributionRow, now: Timestamp) -> Option<State> {
    let overdue = || {
        let spec = row.receipt.request.work.as_deref();
        spec.is_some_and(|spec| spec.deadline <= now)
    };
    Some(match row.receipt.status {
        ContributionStatus::CancelledBeforeDispatch => return None,
        ContributionStatus::Admitted
            if row.approval != ContributionApproval::Current || overdue() =>
        {
            State::Blocked
        }
        ContributionStatus::Admitted if row.open_dependencies => State::Pending,
        ContributionStatus::Admitted => State::Ready,
        ContributionStatus::Pending if row.running => State::Running,
        ContributionStatus::Pending => State::OutcomeUnknown,
        ContributionStatus::Verified { .. } => State::Completed,
        ContributionStatus::Failed => State::Failed,
        ContributionStatus::Cancelled { .. } => State::Cancelled,
    })
}

/// `received` means that this assistant carries it out for the other one. The
/// handle is set with the target.
fn row(
    kind: Kind,
    received: bool,
    state: State,
    revision: u64,
    updated_at: Timestamp,
) -> AssistantWorkRow {
    AssistantWorkRow {
        work: String::new(),
        kind,
        title: None,
        state,
        revision,
        started_at: None,
        updated_at,
        due_at: None,
        attempt: None,
        cause: Some(if received { Cause::Peer } else { Cause::Owner }),
        waiting: None,
        evidence_count: None,
    }
}

impl<'a> Recorded<'a> {
    /// Read before the other sources, so that every time precedes the end of
    /// the whole read. Only the owner's own approving device sees these rows.
    /// A refusal or damaged record becomes a gap and hides nothing else.
    pub(super) fn read(
        visit: &Visit<'a>,
        now: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Self, HostError> {
        let source = &visit.mounted.source;
        let attached = || attached().then_some(()).ok_or(HostError::Revoked);
        let mut found = Self::new(&visit.record.instance);
        if require_delegate_owner(&source.remote, visit.member).is_err() {
            add_gap(&mut found.gaps, Gap::PeersUnreadable);
            return Ok(found);
        }
        attached()?;
        match groups::contributions(source, now) {
            Ok(rows) => {
                for row in &rows {
                    found.contribution(row, now)?;
                }
            }
            Err(_) => add_gap(&mut found.gaps, Gap::PeersUnreadable),
        }
        #[cfg(feature = "onion-internal-probe")]
        {
            attached()?;
            match peer::recorded(&source.remote, found.instance) {
                Ok((rows, damaged)) => {
                    if damaged {
                        add_gap(&mut found.gaps, Gap::PeersUnreadable);
                    }
                    for row in rows {
                        found.peer(row)?;
                    }
                }
                Err(_) => add_gap(&mut found.gaps, Gap::PeersUnreadable),
            }
        }
        attached()?;
        Ok(found)
    }

    fn new(instance: &'a AssistantInstanceKey) -> Self {
        Self {
            instance,
            rows: Vec::new(),
            gaps: Vec::new(),
        }
    }

    fn push(
        &mut self,
        target: WorkTarget,
        row: AssistantWorkRow,
        facts: Facts,
    ) -> Result<(), HostError> {
        let item = WorkItem::recorded(self.instance, target, row)?;
        self.rows.push((item, facts));
        Ok(())
    }

    fn contribution(
        &mut self,
        entry: &TeamContributionRow,
        now: Timestamp,
    ) -> Result<(), HostError> {
        let request = &entry.receipt.request;
        let received = request.recipient.instance.key == *self.instance;
        if !received && request.issuer.instance.key != *self.instance {
            return Ok(());
        }
        let Some(state) = state(entry, now) else {
            return Ok(());
        };
        let Some(updated_at) = entry.updated_at else {
            add_gap(&mut self.gaps, Gap::HistoryIncomplete);
            return Ok(());
        };
        let spec = request.work.as_deref();
        let kind = spec.map_or(AssistantContributionKind::VerifyArtifact, |spec| spec.kind);
        let facts = Facts {
            recipient: request.recipient.instance.clone(),
            issuer: request.issuer.instance.clone(),
            purpose: purpose(kind),
            budget: spec.map(|spec| AssistantWorkUsage {
                tokens: Some(spec.max_tokens.get()),
                wall_seconds: Some(u64::from(spec.wall_secs.get())),
                ..AssistantWorkUsage::default()
            }),
            usage: known(AssistantWorkUsage {
                tokens: entry.tokens,
                wall_seconds: entry.wall_secs,
                ..AssistantWorkUsage::default()
            }),
            result: match entry.receipt.status {
                ContributionStatus::Verified { evidence } => Some(evidence.digest),
                _ => None,
            },
            parent: None,
        };
        let target = WorkTarget::Contribution {
            id: WorkId::try_from_str(entry.id.to_string()).map_err(|_| HostError::Revoked)?,
        };
        let revision = entry.revision.get();
        let row = row(Kind::Contribution, received, state, revision, updated_at);
        self.push(target, row, facts)
    }

    #[cfg(feature = "onion-internal-probe")]
    fn peer(&mut self, work: peer::PeerWork) -> Result<(), HostError> {
        let Some(updated_at) = work.updated_at else {
            add_gap(&mut self.gaps, Gap::HistoryIncomplete);
            return Ok(());
        };
        let row = AssistantWorkRow {
            attempt: work.attempt,
            ..row(
                Kind::PeerWork,
                work.received,
                work.state.into(),
                work.revision,
                updated_at,
            )
        };
        let facts = Facts {
            recipient: work.recipient,
            issuer: work.issuer,
            purpose: work.kind.map_or("text_review", purpose),
            budget: known(work.budget),
            usage: work.usage.and_then(known),
            result: work.result,
            parent: work.parent.map(|work| WorkTarget::Peer { work }),
        };
        self.push(WorkTarget::Peer { work: work.work }, row, facts)
    }

    /// Add the rows to the collected ones. What cannot be true at the end of
    /// the read is left out, because one such row would invalidate the answer.
    pub(super) fn merge(self, found: &mut Collected) -> FactsByWork {
        let Self {
            mut rows, mut gaps, ..
        } = self;
        let checked_at = found.checked_at;
        let mut seen: HashSet<String> = found
            .items
            .iter()
            .map(|item| item.row.work.clone())
            .collect();
        let read = rows.len();
        rows.retain(|(item, _)| {
            item.row.updated_at <= checked_at && seen.insert(item.row.work.clone())
        });
        if rows.len() != read {
            add_gap(&mut gaps, Gap::PeersUnreadable);
        }
        if rows.len() > MAX_ROWS {
            rows.sort_by_key(|(item, _)| Reverse(item.row.updated_at));
            rows.truncate(MAX_ROWS);
            add_gap(&mut gaps, Gap::ScanLimit);
        }
        for gap in gaps {
            add_gap(&mut found.gaps, gap);
        }
        let mut facts = HashMap::with_capacity(rows.len());
        for (item, known) in rows {
            facts.insert(item.row.work.clone(), known);
            found.items.push(item);
        }
        facts
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use harw_plan::{PlanId, RevisionId, TaskId};
    use harw_plan_bridge::team_contribution::{
        ApprovedArtifact, ArtifactRead, ContributionReceipt, ContributionRequest, ContributionSpec,
        ReturnSchema, TeamPeer,
    };
    use harw_protocol::uia::{AssistantInstanceId, AssistantScope, CoordinatorRef};
    use harw_types::{NodeId, TenantId};

    use super::*;

    pub(in super::super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    pub(in super::super) fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    pub(in super::super) fn instance(name: &str) -> TestResult<AssistantInstanceRef> {
        let node = NodeId::try_from_str("coordinator")?;
        Ok(AssistantInstanceRef {
            key: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse(name)?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "owner".into(),
                },
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [1; 32],
                epoch: NonZeroU64::MIN,
            },
        })
    }

    fn peer(name: &str) -> TestResult<TeamPeer> {
        Ok(TeamPeer {
            instance: instance(name)?,
            config_revision: NonZeroU64::MIN,
        })
    }

    /// `first` asks `second`. Known use is an explicit zero.
    pub(in super::super) fn entry(
        id: &str,
        status: ContributionStatus,
    ) -> TestResult<TeamContributionRow> {
        let artifact = ApprovedArtifact {
            digest: ContentDigest::of(b"artifact"),
            max_bytes: NonZeroU32::new(64).ok_or("bytes")?,
        };
        Ok(TeamContributionRow {
            id: ContentDigest::of(id.as_bytes()),
            revision: NonZeroU64::MIN,
            receipt: ContributionReceipt {
                request: ContributionRequest {
                    team_id: "team".into(),
                    project: "project".into(),
                    plan_id: PlanId::parse("release")?,
                    plan_revision: RevisionId::new(4),
                    step: TaskId::new("step"),
                    contribution_revision: NonZeroU64::MIN,
                    occurrence: NonZeroU64::MIN,
                    issuer: peer("first")?,
                    recipient: peer("second")?,
                    grant_revision: NonZeroU64::MIN,
                    artifact,
                    work: Some(Box::new(ContributionSpec {
                        request_id: "request-1".into(),
                        kind: AssistantContributionKind::Analysis,
                        return_schema: ReturnSchema::FindingsV1,
                        brief: "Secret brief".into(),
                        criteria: Vec::new(),
                        dependencies: Vec::new(),
                        artifacts: Vec::new(),
                        max_tokens: NonZeroU64::new(400).ok_or("tokens")?,
                        wall_secs: NonZeroU32::new(60).ok_or("wall")?,
                        deadline: at(500)?,
                    })),
                },
                intent: ContentDigest::of(b"intent"),
                reserved_bytes: 64,
                status,
            },
            approval: ContributionApproval::Current,
            work: None,
            running: false,
            updated_at: Some(at(50)?),
            output: None,
            tokens: Some(0),
            wall_secs: Some(0),
            open_dependencies: false,
        })
    }

    pub(in super::super) fn verified() -> ContributionStatus {
        ContributionStatus::Verified {
            evidence: ArtifactRead {
                digest: ContentDigest::of(b"result"),
                bytes: 6,
            },
        }
    }

    pub(in super::super) fn collected(checked_at: i64) -> TestResult<Collected> {
        Ok(Collected {
            items: Vec::new(),
            gaps: Vec::new(),
            schedules: None,
            checked_at: at(checked_at)?,
        })
    }

    pub(in super::super) fn listed(
        key: &AssistantInstanceKey,
        entries: &[TeamContributionRow],
    ) -> TestResult<(Collected, FactsByWork)> {
        let mut found = Recorded::new(key);
        for entry in entries {
            found.contribution(entry, at(100)?)?;
        }
        let mut all = collected(100)?;
        let facts = found.merge(&mut all);
        Ok((all, facts))
    }

    #[test]
    fn every_contribution_status_keeps_its_meaning() -> TestResult {
        use ContributionStatus::*;
        let shown = |entry: &TeamContributionRow, now| -> TestResult<_> {
            Ok(state(entry, at(now)?))
        };
        for (status, expected) in [
            (CancelledBeforeDispatch, None),
            (Admitted, Some(State::Ready)),
            (Pending, Some(State::OutcomeUnknown)),
            (verified(), Some(State::Completed)),
            (Failed, Some(State::Failed)),
            (Cancelled { started: false }, Some(State::Cancelled)),
            (Cancelled { started: true }, Some(State::Cancelled)),
        ] {
            assert_eq!(shown(&entry("one", status)?, 100)?, expected);
        }
        let mut running = entry("one", Pending)?;
        running.running = true;
        assert_eq!(shown(&running, 100)?, Some(State::Running));
        let mut waiting = entry("one", Admitted)?;
        waiting.open_dependencies = true;
        assert_eq!(shown(&waiting, 100)?, Some(State::Pending));
        // Nothing starts it any more, so it does not only wait.
        assert_eq!(shown(&waiting, 500)?, Some(State::Blocked));
        waiting.approval = ContributionApproval::Revoked;
        assert_eq!(shown(&waiting, 100)?, Some(State::Blocked));
        Ok(())
    }

    #[test]
    fn both_parties_list_their_own_row_and_nobody_else_does() -> TestResult {
        let entries = [entry("one", verified())?];
        let (first, facts) = listed(&instance("first")?.key, &entries)?;
        let (second, _) = listed(&instance("second")?.key, &entries)?;
        let (third, _) = listed(&instance("third")?.key, &entries)?;
        assert!(third.items.is_empty() && third.gaps.is_empty());
        let (asked, received) = (&first.items[0].row, &second.items[0].row);
        assert_ne!(asked.work, received.work);
        assert_eq!(asked.cause, Some(Cause::Owner));
        assert_eq!(received.cause, Some(Cause::Peer));
        assert_eq!(asked.kind, Kind::Contribution);
        assert!(asked.title.is_none() && asked.started_at.is_none());
        let known = facts.get(&asked.work).ok_or("facts")?;
        assert_eq!(known.purpose, "analysis");
        assert_eq!(known.budget.and_then(|budget| budget.tokens), Some(400));
        assert_eq!(known.result, Some(ContentDigest::of(b"result")));
        Ok(())
    }

    #[test]
    fn a_missing_time_leaves_the_row_out_and_is_reported() -> TestResult {
        let mut lost = entry("lost", ContributionStatus::Pending)?;
        lost.updated_at = None;
        let entries = [lost, entry("kept", verified())?];
        let (all, facts) = listed(&instance("first")?.key, &entries)?;
        assert_eq!((all.items.len(), facts.len()), (1, 1));
        assert_eq!(all.gaps, [Gap::HistoryIncomplete]);
        Ok(())
    }

    #[test]
    fn unknown_use_is_not_zero_and_measured_zero_is_not_unknown() -> TestResult {
        let key = instance("first")?.key;
        let usage = |tokens, wall_secs| -> TestResult<_> {
            let mut entry = entry("one", ContributionStatus::Failed)?;
            (entry.tokens, entry.wall_secs) = (tokens, wall_secs);
            let (_, facts) = listed(&key, &[entry])?;
            Ok(facts.into_values().next().ok_or("facts")?.usage)
        };
        assert!(usage(None, None)?.is_none());
        let partly = usage(None, Some(7))?.ok_or("usage")?;
        assert_eq!((partly.tokens, partly.wall_seconds), (None, Some(7)));
        let zero = usage(Some(0), None)?.ok_or("usage")?;
        assert_eq!((zero.tokens, zero.wall_seconds), (Some(0), None));
        Ok(())
    }

    #[test]
    fn a_future_time_or_second_handle_becomes_a_gap() -> TestResult {
        let mut future = entry("future", verified())?;
        future.updated_at = Some(at(101)?);
        let twin = || entry("one", verified());
        for entries in [vec![future, twin()?], vec![twin()?, twin()?]] {
            let (all, facts) = listed(&instance("first")?.key, &entries)?;
            assert_eq!((all.items.len(), facts.len()), (1, 1));
            assert_eq!(all.gaps, [Gap::PeersUnreadable]);
        }
        Ok(())
    }

    #[test]
    fn too_many_rows_keep_the_newest_and_name_the_limit() -> TestResult {
        let mut entries = Vec::new();
        for index in 0..=MAX_ROWS {
            let mut entry = entry(&format!("entry-{index}"), verified())?;
            entry.updated_at = Some(at(if index == 0 { 10 } else { 50 })?);
            entries.push(entry);
        }
        let (all, _) = listed(&instance("first")?.key, &entries)?;
        assert_eq!(all.items.len(), MAX_ROWS);
        assert_eq!(all.gaps, [Gap::ScanLimit]);
        let oldest = at(10)?;
        assert!(all.items.iter().all(|item| item.row.updated_at > oldest));
        Ok(())
    }
}
