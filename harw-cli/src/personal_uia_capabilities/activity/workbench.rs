//! Local owner view of exact, previously admitted personal activities.

use std::path::Path;

#[cfg(feature = "onion-internal-probe")]
use harw_core::admission::IDEMPOTENT_WORK_ID_PREFIX;
use harw_session_store::trigger::TriggerJobStatus;
use serde_json::{Value, json};

use super::{
    AssistantJobState, ContentDigest, GlobalArgs, HostError, Printer, Timestamp, WorkId,
    open_target, owner_admission, unavailable,
};
use crate::personal_uia_cycle::{execution, require_local_writer};

const MAX_ACTIVITIES: usize = 8;
const UNAVAILABLE: &str = "Die ausgewählten Aktivitäten sind nicht verfügbar.";

pub(crate) fn run(
    global: &GlobalArgs,
    device: &str,
    instance: &str,
    ids: &[String],
) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|_| UNAVAILABLE)?;
    let value = snapshot(global, device, instance, ids, &cwd)?;
    let text = serde_json::to_string_pretty(&value).map_err(|_| UNAVAILABLE)?;
    Printer::new(global.output()).value(&text, value)
}

fn selection(ids: &[String]) -> Result<Vec<WorkId>, String> {
    if !(1..=MAX_ACTIVITIES).contains(&ids.len()) {
        return Err("Bitte eine bis acht Auftrags-IDs angeben.".into());
    }
    let mut selected = Vec::with_capacity(ids.len());
    for id in ids {
        let suffix = id
            .strip_prefix("trigger-")
            .or_else(|| id.strip_prefix("work-driver-"));
        #[cfg(feature = "onion-internal-probe")]
        let suffix = suffix.or_else(|| id.strip_prefix(IDEMPOTENT_WORK_ID_PREFIX));
        let suffix = suffix.ok_or(UNAVAILABLE)?;
        let digest = suffix.parse::<ContentDigest>().map_err(|_| UNAVAILABLE)?;
        let work = WorkId::try_from_str(id).map_err(|_| UNAVAILABLE)?;
        if digest.to_string() != suffix || selected.contains(&work) {
            return Err(UNAVAILABLE.into());
        }
        selected.push(work);
    }
    Ok(selected)
}

pub(crate) fn snapshot(
    global: &GlobalArgs,
    device: &str,
    instance: &str,
    ids: &[String],
    cwd: &Path,
) -> Result<Value, String> {
    let selected = selection(ids)?;
    let (home, target) = open_target(global, device, Some(instance)).map_err(|_| UNAVAILABLE)?;
    if global
        .profile
        .as_deref()
        .is_some_and(|name| name != target.profile_name())
    {
        return Err(UNAVAILABLE.into());
    }
    target
        .with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
            require_local_writer(&target)?;
            let read = |receipts: &[(WorkId, Value)]| {
                let mut activities = Vec::with_capacity(selected.len());
                for work in &selected {
                    if let Some((_, receipt)) = receipts.iter().find(|(id, _)| id == work) {
                        activities.push(receipt.clone());
                        continue;
                    }
                    let (kind, state, revision, updated) = if work.as_str().starts_with("trigger-")
                    {
                        let status = execution::workbench_status(&home, cwd, &target, epoch, work)?;
                        (
                            "intent_cycle",
                            cycle_state(&status)?,
                            status.revision,
                            status.updated_at,
                        )
                    } else {
                        let (_, approved) =
                            owner_admission(&home, cwd, &target, directory, record, work)?;
                        let request = approved.selector(epoch);
                        let status = approved.status(&request, Timestamp::now())?;
                        (
                            "work_driver",
                            status.state,
                            status.job_revision,
                            status.updated_at,
                        )
                    };
                    // Preserve argument order. Never serialize a request, job or origin here.
                    activities.push(json!({
                        "kind": kind, "state": state, "revision": revision, "updated_at": updated,
                    }));
                }
                require_local_writer(&target)?;
                if harw_home::active_profile_name(&home) != target.profile_name() {
                    return Err(unavailable());
                }
                Ok(json!({"version": 1, "activities": activities}))
            };
            #[cfg(feature = "onion-internal-probe")]
            if selected
                .iter()
                .any(|work| work.as_str().starts_with(IDEMPOTENT_WORK_ID_PREFIX))
            {
                return crate::personal_uia_team::peer::with_receipts(
                    &home, &target, epoch, &selected, read,
                );
            }
            target.with_current_activity_grant(epoch, || read(&[]))
        })
        .map_err(|_| UNAVAILABLE.to_owned())
}

// Same lifecycle and disposition pairs as the SessionHost status projection.
pub(super) fn cycle_state(status: &TriggerJobStatus) -> Result<AssistantJobState, HostError> {
    use harw_job_runtime::JobDisposition as Disposition;
    use harw_protocol::uia::AssistantJobState as State;
    use harw_session_store::trigger::TriggerJobState as Job;

    Ok(match (status.state, status.disposition) {
        (Job::Pending, Disposition::Active) => State::Pending,
        (Job::Ready, Disposition::Active) => State::Ready,
        (Job::Running, Disposition::Active) => State::Running,
        (Job::OutcomeUnknown, Disposition::Active) => State::OutcomeUnknown,
        (Job::Blocked, Disposition::Blocked) => State::Blocked,
        (Job::Completed, Disposition::Succeeded) => State::Completed,
        (Job::Failed, Disposition::Failed) => State::Failed,
        (Job::Failed, Disposition::TimedOut) => State::TimedOut,
        (Job::Cancelled, Disposition::Cancelled) => State::Cancelled,
        _ => return Err(unavailable()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command, UiaAction};
    use clap::Parser as _;

    #[test]
    fn exact_workbench_selection_is_required_bounded_and_ordered()
    -> Result<(), Box<dyn std::error::Error>> {
        let cycle = format!("trigger-{}", ContentDigest::of(b"cycle"));
        let driver = format!("work-driver-{}", ContentDigest::of(b"driver"));
        let base = ["harw", "--json", "uia", "workbench", "--device", "phone"];
        let args = ["--work-id", cycle.as_str(), "--work-id", driver.as_str()];
        assert!(Cli::try_parse_from(base.into_iter().chain(args)).is_err());
        let named = base.into_iter().chain(["--instance", "named"]);
        assert!(Cli::try_parse_from(named.clone()).is_err());
        let cli = Cli::try_parse_from(named.chain(args))?;
        let Some(Command::Uia {
            action: UiaAction::Workbench { work_id, .. },
        }) = cli.command
        else {
            return Err("workbench command expected".into());
        };
        assert!(cli.global.json);
        let selected = selection(&work_id)?;
        assert_eq!(
            selected.iter().map(WorkId::as_str).collect::<Vec<_>>(),
            [cycle.as_str(), driver.as_str()]
        );
        assert!(selection(&[]).is_err());
        assert!(selection(&[cycle.clone(), cycle]).is_err());
        assert!(selection(&["trigger-../../private".to_owned()]).is_err());
        let peer = format!("idem-{}", ContentDigest::of(b"peer"));
        assert_eq!(
            selection(&[peer]).is_ok(),
            cfg!(feature = "onion-internal-probe")
        );
        assert!(selection(&["idem-../../private".to_owned()]).is_err());
        let many: Vec<_> = (0..=MAX_ACTIVITIES)
            .map(|n| format!("trigger-{}", ContentDigest::of(&n.to_le_bytes())))
            .collect();
        assert!(selection(&many).is_err());
        Ok(())
    }
}
