//! Bounded due pass shared by gateway supervision and the Owner CLI.
//! Only the network request leaves the short authority transaction.
//! Recovery proceeds by the original job, then the original inbox event.

use std::{os::fd::AsFd as _, path::Path};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_ops::workbench::agenda::{Action, Binding, Entry, MAX_ACTIVE, Notification, Run, Status};
use harw_protocol::uia::AssistantInstanceRef;
use harw_session_host::HostError;
use harw_types::{DeviceId, WorkId};
use jiff::Timestamp;

use crate::{
    personal_uia_grant::Target,
    personal_uia_outreach::enqueue_reminder,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

use super::{
    Mount, Owner, Session,
    jobs::{self, Attempt, Receipt, Step},
    research::Started,
    store::due_devices,
    unavailable, with_owner,
};

const SWEEP_ERROR: &str = "Ein geplanter Notizbuchvorgang konnte nicht geprüft werden.";

#[derive(Default)]
struct Routes {
    due: Vec<(AssistantInstanceRef, Vec<DeviceId>)>,
    failed: bool,
}

fn routes(remote_dir: &Path, mounted: &[AssistantInstanceRef]) -> Result<Routes, HostError> {
    let remote = open_private(remote_dir)?;
    let index = load_profile(&remote)?;
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    ensure_owned_directory(&state)?;
    let now = Timestamp::now();
    let mut routes = Routes::default();
    for instance in mounted {
        let Some(slot) = index.slot(&instance.key) else {
            continue;
        };
        // Keep shared profile errors fatal. A damaged notebook can only
        // withhold its own work, even if it is the first mounted instance.
        match slot
            .open_root(&state, &instance.key)
            .and_then(|dir| due_devices(&dir, now))
        {
            Ok(devices) if !devices.is_empty() => routes.due.push((instance.clone(), devices)),
            Ok(_) => {}
            Err(_) => routes.failed = true,
        }
    }
    Ok(routes)
}

/// Called by the gateway only for currently mounted local instances.
/// No global scan, no loop per schedule, no model initialization or wake
/// when no routing prefix is due. An unavailable device cannot authorize a
/// replacement device with the same label.
pub(crate) async fn tick(
    home: &Path,
    remote_dir: &Path,
    instances: &[AssistantInstanceRef],
) -> Result<(), String> {
    if instances.is_empty() {
        return Ok(());
    }
    let Routes { due, mut failed } = routes(remote_dir, instances).map_err(|_| SWEEP_ERROR)?;
    let mut passes = tokio::task::JoinSet::new();
    for (instance, devices) in due {
        let home = home.to_path_buf();
        let remote = remote_dir.to_path_buf();
        passes.spawn(async move {
            let mount = Mount {
                remote: &remote,
                instance: &instance,
            };
            let mut failed = false;
            for device in devices {
                let Ok(target) =
                    Target::open(&home, &device, Some(instance.key.instance_id.as_str())).await
                else {
                    // Revoked memberships cannot be used to inspect private data.
                    continue;
                };
                match run_due(&home, &target, Some(mount), None).await {
                    Ok(_) | Err(HostError::Revoked | HostError::Busy(_)) => {}
                    Err(_) => failed = true,
                }
            }
            failed
        });
    }
    while let Some(done) = passes.join_next().await {
        failed |= !matches!(done, Ok(false));
    }
    if failed {
        Err(SWEEP_ERROR.to_owned())
    } else {
        Ok(())
    }
}

enum Advance {
    Fetch(Attempt, Started),
    Done(Option<Run>),
}

/// A manual pass cannot force an early occurrence, enlarge a budget or skip
/// review. Process reminder publications first and at most one network check
/// per pass. The notebook transaction protects against competing callers.
pub(super) async fn run_due(
    home: &Path,
    target: &Target,
    mount: Option<Mount<'_>>,
    selected: Option<&WorkId>,
) -> Result<Vec<Run>, HostError> {
    let ids = with_owner(home, target, mount, |owner, session| {
        let binding = owner.enrollment(session)?;
        let now = Timestamp::now();
        if let Some(id) = selected {
            authorized(owner, session, &binding, id)?;
        }
        let mut ids = session
            .state
            .agenda
            .entries
            .iter()
            .filter(|row| row.binding == binding && selected.is_none_or(|id| &row.plan.id == id))
            .filter_map(|row| {
                let wake = row.wake()?;
                (wake <= now).then(|| (row.plan.research(), wake, row.plan.id.clone()))
            })
            .collect::<Vec<_>>();
        ids.sort_by_key(|(web, at, _)| (*web, *at));
        Ok(ids)
    })?;
    let mut results = Vec::new();
    let mut fetch_started = false;
    let mut error = None;
    for (web, _, id) in ids.into_iter().take(MAX_ACTIVE) {
        if web && fetch_started {
            continue;
        }
        let advance = with_owner(home, target, mount, |owner, session| {
            begin(owner, session, &id)
        });
        let result = match advance {
            Ok(Advance::Done(result)) => Ok(result),
            Ok(Advance::Fetch(attempt, request)) => {
                fetch_started = true;
                let observation = request.observe().await;
                with_owner(home, target, mount, |owner, session| {
                    let binding = owner.enrollment(session)?;
                    let row = authorized(owner, session, &binding, &id)?;
                    if session.state.notes.resolve(&row.plan.source).is_none() {
                        return Err(HostError::Revoked);
                    }
                    if !row.plan.research() {
                        return Err(HostError::Revoked);
                    }
                    let deadline = row.plan.expires_at;
                    let receipt = jobs::complete(owner, row, &attempt, observation)?;
                    record(owner, session, &id, receipt, deadline).map(Some)
                })
            }
            Err(reason) => Err(reason),
        };
        match result {
            Ok(Some(run)) => results.push(run),
            Ok(None) => {}
            Err(reason) => error = Some(reason),
        }
    }
    match error {
        Some(error) => Err(error),
        None => Ok(results),
    }
}

fn authorized<'a>(
    owner: &Owner<'_>,
    session: &'a Session<'_>,
    binding: &Binding,
    id: &WorkId,
) -> Result<&'a Entry, HostError> {
    let row = session.state.agenda.find(id).ok_or(HostError::NotFound)?;
    if &row.binding != binding || owner.approval(binding, &row.plan)? != row.approval {
        return Err(HostError::Revoked);
    }
    Ok(row)
}

fn begin(owner: &Owner<'_>, session: &mut Session<'_>, id: &WorkId) -> Result<Advance, HostError> {
    let binding = owner.enrollment(session)?;
    let row = authorized(owner, session, &binding, id)?;
    let now = Timestamp::now();
    let expiry = row.plan.expires_at;
    let revoked = session.state.scheduling.iter().any(|grant| {
        grant.reminders.contains(id) && grant.config_revision != owner.record.config_revision
    });
    if revoked || now >= expiry || session.state.notes.resolve(&row.plan.source).is_none() {
        let status = if revoked {
            Status::Revoked
        } else if now >= expiry {
            Status::Expired
        } else {
            Status::SourceChanged
        };
        let row = session
            .state
            .agenda
            .find_mut(id)
            .ok_or(HostError::NotFound)?;
        invalidate(owner, row, status)?;
        session.save(owner.grant.expires_at)?;
        return Ok(Advance::Done(None));
    }
    if row.wake().is_none_or(|wake| now < wake) {
        return Ok(Advance::Done(None));
    }
    let plan = row.plan.clone();
    if let Some(advance) = super::calendar::with_permission(owner, &plan, |deadline| {
        begin_current(owner, session, id, &binding, deadline)
    })? {
        return Ok(advance);
    }
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    invalidate(owner, row, Status::SourceChanged)?;
    session.save(owner.grant.expires_at)?;
    Ok(Advance::Done(None))
}

fn begin_current(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    deadline: Timestamp,
) -> Result<Advance, HostError> {
    let row = authorized(owner, session, binding, id)?;
    let now = Timestamp::now();
    if now >= deadline {
        return Err(HostError::Revoked);
    }
    let expiry = row.plan.expires_at;
    if row
        .runs
        .iter()
        .any(|run| run.inbox == Notification::Pending)
    {
        return deliver(owner, session, id, deadline).map(|run| Advance::Done(Some(run)));
    }
    let already_reserved = row.reservation.is_some();
    let Some(_) = session
        .state
        .agenda
        .reserve(id, binding, &session.state.notes, now)
        .map_err(super::denied)?
    else {
        return Ok(Advance::Done(None));
    };
    if !already_reserved {
        // Persist the logical slot and rolling charge before the job outbox.
        session.save(expiry.min(owner.grant.expires_at))?;
    }
    let row = authorized(owner, session, binding, id)?;
    match jobs::begin(owner, row)? {
        Step::Waiting => Ok(Advance::Done(None)),
        Step::Fetch(attempt, request) => Ok(Advance::Fetch(attempt, request)),
        Step::Cancelled => {
            let row = session
                .state
                .agenda
                .find_mut(id)
                .ok_or(HostError::NotFound)?;
            row.stop(Status::Cancelled);
            session.save(owner.grant.expires_at)?;
            Ok(Advance::Done(None))
        }
        Step::Committed(receipt) => {
            record(owner, session, id, receipt, deadline).map(|run| Advance::Done(Some(run)))
        }
    }
}

fn record(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    receipt: Receipt,
    contact_deadline: Timestamp,
) -> Result<Run, HostError> {
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    let deadline = row.plan.expires_at.min(owner.grant.expires_at);
    let reserved = row.reservation.ok_or_else(unavailable)?;
    let result = row
        .finish(
            reserved,
            receipt.work_id,
            receipt.completed_at,
            receipt.observation,
            Timestamp::now(),
        )
        .map_err(super::denied)?
        .clone();
    // A crash before this write reopens the terminal JobStore result. A
    // crash afterwards sees only the pending notification, never a new GET.
    session.save(deadline)?;
    if result.inbox == Notification::Pending {
        deliver(owner, session, id, contact_deadline)
    } else {
        Ok(result)
    }
}

fn deliver(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    contact_deadline: Timestamp,
) -> Result<Run, HostError> {
    let binding = owner.enrollment(session)?;
    let row = authorized(owner, session, &binding, id)?;
    let source = session
        .state
        .notes
        .resolve(&row.plan.source)
        .ok_or(HostError::Revoked)?;
    let run = row
        .runs
        .iter()
        .find(|run| run.inbox == Notification::Pending)
        .ok_or_else(unavailable)?;
    let deadline = row.plan.expires_at.min(owner.grant.expires_at);
    owner.require_live(deadline)?;
    let message = match &row.plan.action {
        Action::Reminder | Action::PersonaAnniversary { .. } => source.text.clone(),
        Action::SetupHealth {
            notify_changes: true,
            ..
        } if run.delta.is_some_and(|delta| delta.material()) => {
            format!(
                "Lokaler Einrichtungsstand für {} geändert. Details im Notizbuch.",
                id.as_str()
            )
        }
        Action::Research {
            notify_changes: true,
            ..
        } if run.delta.is_some_and(|delta| delta.material()) => {
            // No fetched text, URLs or inferred instructions in the inbox.
            format!(
                "Die geprüfte Quelle für {} hat sich geändert. Details im Notizbuch.",
                id.as_str()
            )
        }
        _ => return Err(HostError::Revoked),
    };
    enqueue_reminder(
        owner.dir,
        owner.record,
        owner.target.member(),
        &run.work_id,
        &message,
        run.reservation.due_at,
        run.completed_at,
        owner.grant.revision,
        deadline.min(contact_deadline),
    )?;
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    let run = row
        .runs
        .iter_mut()
        .find(|run| run.inbox == Notification::Pending)
        .ok_or_else(unavailable)?;
    run.inbox = Notification::Published;
    let result = run.clone();
    session.save(deadline)?;
    Ok(result)
}

pub(super) fn invalidate(
    owner: &Owner<'_>,
    row: &mut Entry,
    status: Status,
) -> Result<(), HostError> {
    jobs::cancel(owner, row)?;
    row.suppress_pending();
    row.stop(status);
    Ok(())
}
