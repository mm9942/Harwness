use std::{
    fs,
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::PermissionsExt as _,
};

use harw_plan::{PlanId, RevisionId, TaskId};
use harw_plan_bridge::team_contribution::{
    ApprovedArtifact, ContributionRequest, PeerReadGrant, TeamAuthority, TeamResult,
};
use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
use harw_types::Clock;
use jiff::SignedDuration;

use super::super::tests::paused_record;
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct CurrentOwner;

impl TeamAuthority for CurrentOwner {
    fn with_current_owner<T>(
        &self,
        _: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        operation(&SystemClock)
    }

    fn with_current_peer<T>(
        &self,
        _: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        operation(&SystemClock)
    }
}

fn peer(record: &PersonalUiaRecord) -> TeamPeer {
    TeamPeer {
        instance: AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch: NonZeroU64::MIN,
            },
        },
        config_revision: record.config_revision,
    }
}

fn grant(team: &str, issuer: &TeamPeer, recipient: &TeamPeer) -> TestResult<PeerReadGrant> {
    Ok(PeerReadGrant {
        team_id: team.into(),
        project: "release-project".into(),
        plan_id: PlanId::parse("release")?,
        plan_revision: RevisionId::new(4),
        step: TaskId::new("verify-evidence"),
        contribution_revision: NonZeroU64::MIN,
        occurrence: NonZeroU64::MIN,
        issuer: issuer.clone(),
        recipient: recipient.clone(),
        artifact: ApprovedArtifact {
            digest: ContentDigest::of(b"reviewed release evidence"),
            max_bytes: NonZeroU32::new(32).ok_or("test limit")?,
        },
        revision: NonZeroU64::MIN,
        expires_at: Timestamp::now().checked_add(SignedDuration::from_secs(600))?,
        team_bytes: NonZeroU64::new(64).ok_or("test budget")?,
        revoked: false,
        work: None,
    })
}

#[test]
fn retirement_settles_and_withdraws_only_its_own_rows() -> TestResult {
    let root = tempfile::tempdir()?;
    let evidence = root.path().join("evidence");
    fs::create_dir(&evidence)?;
    fs::set_permissions(&evidence, fs::Permissions::from_mode(0o700))?;
    let store = TeamContributionStore::open(&root.path().join("ledger"))?;
    let record = paused_record("first")?;
    let [first, second, third] = [
        peer(&record),
        peer(&paused_record("second")?),
        peer(&paused_record("third")?),
    ];
    let own = grant("review", &first, &second)?;
    let foreign = grant("other", &second, &third)?;
    for row in [&own, &foreign] {
        store.replace_grant(&CurrentOwner, None, row)?;
        let request = ContributionRequest {
            team_id: row.team_id.clone(),
            project: row.project.clone(),
            plan_id: row.plan_id.clone(),
            plan_revision: row.plan_revision,
            step: row.step.clone(),
            contribution_revision: row.contribution_revision,
            occurrence: row.occurrence,
            issuer: row.issuer.clone(),
            recipient: row.recipient.clone(),
            grant_revision: row.revision,
            artifact: row.artifact,
            work: None,
        };
        store.submit(&CurrentOwner, &evidence, &request)?;
    }

    let listed = |instance: &AssistantInstanceKey| -> TestResult<Found> {
        Ok(found(&views(&store, &record)?, instance))
    };
    let before = listed(&record.instance)?;
    assert_eq!(before.holdings.len(), 1);
    assert_eq!(before.work.len(), 1);
    assert_eq!(before.work[0].state, OpenWorkState::Queued);
    assert!(before.work[0].settleable);

    let actor = || ApprovalActor::Operator { id: "owner".into() };
    let foreign_work = listed(&third.instance.key)?.work[0].work.clone();
    assert!(stop(&store, &record, &foreign_work, actor(), &|| true).is_err());
    let work = &before.work[0].work;
    assert!(stop(&store, &record, work, actor(), &|| false).is_err());
    for _ in 0..2 {
        assert_eq!(
            stop(&store, &record, work, actor(), &|| true)?,
            Outcome::Cancelled
        );
    }
    for _ in 0..2 {
        revoke(&store, &record, &|| true)?;
    }
    let after = listed(&record.instance)?;
    assert!(after.holdings.is_empty());
    assert!(after.work.is_empty());
    let other = listed(&third.instance.key)?;
    assert_eq!(other.holdings.len(), 1);
    assert_eq!(other.work.len(), 1);
    Ok(())
}
