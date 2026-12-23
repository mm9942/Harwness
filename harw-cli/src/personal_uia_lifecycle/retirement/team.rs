//! The local team ledger belongs to the owner and is shared by all of their
//! assistants. Only grants and contributions naming the exact instance are
//! listed and withdrawn.

use std::{io, path::PathBuf};

use harw_plan_bridge::team_contribution::{
    ContributionStatus, TeamContributionRow, TeamContributionStore, TeamError, TeamHandle,
    TeamLedgerView, TeamPeer,
};
use harw_protocol::uia::{AssistantGroupRole, AssistantInstanceKey};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ApprovalActor, ContentDigest, SystemClock};
use jiff::Timestamp;

use super::{Found, Holding, OpenWorkState, Outcome, WorkItem, WorkKind, actor, still_current};
use crate::{
    personal_uia_grant::{GrantTerm, Target},
    personal_uia_provision::open_private,
    personal_uia_team::groups::involving,
};

fn unavailable(_: TeamError) -> HostError {
    HostError::Storage("Der Teamspeicher ist nicht verfügbar.".into())
}

fn owner_directory(target: &Target, record: &PersonalUiaRecord) -> Result<PathBuf, HostError> {
    let scope = serde_json::to_vec(&("harw.team.owner/v1", &record.instance.scope))
        .map_err(|_| HostError::Revoked)?;
    Ok(target
        .remote_dir()
        .join("personal-uia-teams")
        .join(ContentDigest::of(&scope).to_string()))
}

fn ledger(
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<Option<TeamContributionStore>, HostError> {
    let path = owner_directory(target, record)?.join("ledger");
    match open_private(&path) {
        Ok(_) => TeamContributionStore::open_existing(&path)
            .map(Some)
            .map_err(unavailable),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn views(
    store: &TeamContributionStore,
    record: &PersonalUiaRecord,
) -> Result<Vec<TeamLedgerView>, HostError> {
    store
        .ledgers(&record.instance.scope, Timestamp::now())
        .map_err(unavailable)
}

fn names(issuer: &TeamPeer, recipient: &TeamPeer, instance: &AssistantInstanceKey) -> bool {
    issuer.instance.key == *instance || recipient.instance.key == *instance
}

fn concerns(row: &TeamContributionRow, instance: &AssistantInstanceKey) -> bool {
    let request = &row.receipt.request;
    names(&request.issuer, &request.recipient, instance)
}

/// The job ID, or the recorded intent of a contribution without a job.
fn work_id(row: &TeamContributionRow) -> String {
    row.work.as_ref().map_or_else(
        || row.receipt.intent.to_string(),
        |work| work.as_str().to_owned(),
    )
}

/// Teams naming this assistant, and the devices which reach teams over it. A
/// membership gives no right and stays recorded. A release works only through
/// an active assistant, so it ends with the retirement itself.
pub(super) fn groups(
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<Vec<Holding>, HostError> {
    let found = involving(target, record)?;
    let teams = found.teams.into_iter().map(|team| Holding {
        revision: Some(team.revision.get()),
        state: Some(if team.archived {
            "archived"
        } else if team.coordinator {
            "coordinator"
        } else {
            match team.role {
                AssistantGroupRole::Contributor => "contributor",
                AssistantGroupRole::Reviewer => "reviewer",
            }
        }),
        ..Holding::kept("group", team.id)
    });
    let releases = found.releases.into_iter().map(|release| Holding {
        revision: Some(release.revision.get()),
        state: Some(if release.writable { "manage" } else { "read" }),
        term: Some(GrantTerm::new(Some(release.expires_at))),
        ..Holding::ends("group_release", release.device.as_str())
    });
    Ok(teams.chain(releases).collect())
}

pub(super) fn holdings(target: &Target, record: &PersonalUiaRecord) -> Result<Found, HostError> {
    match ledger(target, record)? {
        Some(store) => Ok(found(&views(&store, record)?, &record.instance)),
        None => Ok(Found::default()),
    }
}

fn found(views: &[TeamLedgerView], instance: &AssistantInstanceKey) -> Found {
    let mut found = Found::default();
    for view in views {
        for row in &view.grants {
            let grant = &row.grant;
            if !grant.revoked && names(&grant.issuer, &grant.recipient, instance) {
                found.holdings.push(Holding {
                    revision: Some(grant.revision.get()),
                    term: Some(GrantTerm::new(Some(grant.expires_at))),
                    ..Holding::ends("team_grant", row.id.to_string())
                });
            }
        }
        for row in &view.contributions {
            let state = match row.receipt.status {
                ContributionStatus::Admitted => OpenWorkState::Queued,
                ContributionStatus::Pending => OpenWorkState::Uncertain,
                _ => continue,
            };
            if concerns(row, instance) {
                found.work.push(WorkItem {
                    work: work_id(row),
                    kind: WorkKind::Team,
                    state,
                    attempt: row.revision.get(),
                    // A read reserved without a job cannot be fenced.
                    settleable: state == OpenWorkState::Queued || row.work.is_some(),
                });
            }
        }
    }
    found
}

fn outcome(status: ContributionStatus) -> Option<Outcome> {
    Some(match status {
        ContributionStatus::CancelledBeforeDispatch
        | ContributionStatus::Cancelled { started: false } => Outcome::Cancelled,
        ContributionStatus::Cancelled { started: true } => Outcome::Stopped,
        ContributionStatus::Verified { .. } => Outcome::Completed,
        ContributionStatus::Failed => Outcome::Failed,
        ContributionStatus::Admitted | ContributionStatus::Pending => return None,
    })
}

pub(super) fn settle(
    target: &Target,
    record: &PersonalUiaRecord,
    work: &str,
) -> Result<Outcome, HostError> {
    let store = ledger(target, record)?.ok_or(HostError::Revoked)?;
    stop(&store, record, work, actor(target), &|| {
        still_current(target)
    })
}

fn stop(
    store: &TeamContributionStore,
    record: &PersonalUiaRecord,
    work: &str,
    actor: ApprovalActor,
    current: &dyn Fn() -> bool,
) -> Result<Outcome, HostError> {
    for view in views(store, record)? {
        let Some(row) = view
            .contributions
            .iter()
            .find(|row| concerns(row, &record.instance) && work_id(row) == work)
        else {
            continue;
        };
        if let Some(outcome) = outcome(row.receipt.status) {
            return Ok(outcome);
        }
        let handle = TeamHandle {
            owner: &record.instance.scope,
            team_id: &view.team_id,
            id: row.id,
            expected: row.revision,
        };
        let stopped = store
            .stop_contribution(&handle, actor, &SystemClock, current)
            .map_err(unavailable)?;
        return outcome_of(&stopped);
    }
    Err(HostError::Revoked)
}

fn outcome_of(row: &TeamContributionRow) -> Result<Outcome, HostError> {
    outcome(row.receipt.status).ok_or(HostError::Revoked)
}

pub(super) fn withdraw(target: &Target, record: &PersonalUiaRecord) -> Result<(), HostError> {
    match ledger(target, record)? {
        Some(store) => revoke(&store, record, &|| still_current(target)),
        None => Ok(()),
    }
}

fn revoke(
    store: &TeamContributionStore,
    record: &PersonalUiaRecord,
    current: &dyn Fn() -> bool,
) -> Result<(), HostError> {
    for view in views(store, record)? {
        for row in &view.grants {
            let grant = &row.grant;
            if grant.revoked || !names(&grant.issuer, &grant.recipient, &record.instance) {
                continue;
            }
            let handle = TeamHandle {
                owner: &record.instance.scope,
                team_id: &view.team_id,
                id: row.id,
                expected: grant.revision,
            };
            store.revoke_grant(&handle, current).map_err(unavailable)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
