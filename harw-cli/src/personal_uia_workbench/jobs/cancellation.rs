//! Cancellation is itself a durable handoff. The trigger must stop admitting
//! work before the matching job is cancelled, including when a crash left
//! only a committed trigger intent. An interrupted stop beats a later wake.

use super::*;

pub(super) fn stop(owner: &Owner<'_>, row: &Entry) -> Result<(), HostError> {
    if row.reservation.is_some() {
        finish(owner, row, true)?;
    }
    Ok(())
}

pub(super) fn resume(owner: &Owner<'_>, row: &Entry) -> Result<bool, HostError> {
    finish(owner, row, false)
}

fn finish(owner: &Owner<'_>, row: &Entry, requested: bool) -> Result<bool, HostError> {
    let root = runtime_root(owner)?;
    let triggers = TriggerAdmissionStore::new(&root);
    let mut original = schedule(owner, row)?;
    let Some(current) = triggers.get(&original.key).map_err(|_| unavailable())? else {
        if requested {
            // The calendar reservation was saved before trigger creation.
            original.due_at = None;
            triggers
                .create_or_verify(&original)
                .map_err(|_| unavailable())?;
        }
        return Ok(requested);
    };
    if current.due_at.is_some() && !requested {
        return Ok(false);
    }
    if current.fence.owner_epoch > owner.epoch.get() {
        return Err(HostError::Revoked);
    }
    original.fence.owner_epoch = current.fence.owner_epoch;
    original.fence.trigger_revision = current.fence.trigger_revision;
    let mut stopped = original.clone();
    stopped.due_at = None;
    if current == original {
        stopped.fence.trigger_revision = current
            .fence
            .trigger_revision
            .checked_add(1)
            .ok_or_else(unavailable)?;
        triggers
            .replace(&current.fence, &stopped)
            .map_err(|_| unavailable())?;
    } else if current == stopped {
        // A post-fence crash may leave an older ready or running job. Recover
        // the immutable pre-fence request with its original epoch and WorkId.
        original.fence.trigger_revision = current
            .fence
            .trigger_revision
            .checked_sub(1)
            .ok_or_else(unavailable)?;
    } else {
        return Err(HostError::Revoked);
    }
    let jobs = JobStore::new(&root);
    let Some(pending) = triggers
        .reconcile(&stopped.key, &jobs)
        .map_err(|_| unavailable())?
    else {
        return Ok(true);
    };
    if original.fence.trigger_revision == 0
        || original.occurrence_id().as_ref() != Some(pending.work_id())
    {
        return Err(HostError::Revoked);
    }
    let draft = job(
        &original,
        owner.scope,
        row.binding.digest,
        row.reservation.ok_or_else(unavailable)?,
        &row.plan.action,
    )?;
    let occurrence = Occurrence {
        triggers,
        jobs,
        schedule: original,
        draft,
    };
    let stored = occurrence
        .jobs
        .get(pending.work_id())
        .map_err(|_| unavailable())?;
    occurrence.validate(&stored)?;
    if matches!(
        stored.job.state,
        JobState::Pending | JobState::Ready | JobState::Running
    ) {
        occurrence
            .jobs
            .cancel(
                pending.work_id(),
                &CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by: occurrence.draft.scope.submitter().clone(),
                    reason: "notebook authorization ended".into(),
                },
            )
            .map_err(|_| unavailable())?;
    }
    if occurrence
        .triggers
        .reconcile(&stopped.key, &occurrence.jobs)
        .map_err(|_| unavailable())?
        .is_some()
    {
        return Err(unavailable());
    }
    Ok(true)
}

/// Stop at an actual durable boundary without dispatching the notebook job.
#[cfg(test)]
pub(crate) fn reserve_for_restart(
    home: &Path,
    target: &crate::personal_uia_grant::Target,
    id: &WorkId,
    admit: bool,
) -> Result<(TriggerSchedule, harw_session_store::TriggerOccurrence), HostError> {
    crate::personal_uia_workbench::with_owner(home, target, None, |owner, session| {
        let binding = owner.enrollment(session)?;
        let now = Timestamp::now();
        session
            .state
            .agenda
            .reserve(id, &binding, &session.state.notes, now)
            .map_err(super::super::denied)?
            .ok_or_else(unavailable)?;
        session.save(owner.grant.expires_at)?;
        let row = session.state.agenda.find(id).ok_or(HostError::NotFound)?;
        if owner.approval(&binding, &row.plan)? != row.approval {
            return Err(HostError::Revoked);
        }
        let occurrence = Occurrence::open(owner, row)?;
        occurrence
            .triggers
            .create_or_verify(&occurrence.schedule)
            .map_err(|_| unavailable())?;
        let intent = occurrence
            .triggers
            .commit_due(&occurrence.schedule, &occurrence.draft, now)
            .map_err(|_| unavailable())?;
        if admit {
            occurrence.admit(now)?;
        }
        Ok((occurrence.schedule, intent))
    })
}
