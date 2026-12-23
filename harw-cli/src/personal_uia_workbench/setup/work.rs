//! Times and states of the schedules of one enrolled device. No note text,
//! address, search term or observation leaves this reader.

use std::num::NonZeroU64;

use harw_knowledge::workbench::assistant::Notebook;
use harw_ops::workbench::agenda::{Action, Entry, Gap, Observation, Status};
use harw_session_host::{
    AssistantNotebookWitness, HostError, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord,
};
use harw_types::WorkId;
use jiff::Timestamp;

use super::{
    Session, Snapshot, Source, Witness, notebook_binding, notebook_scope, require_delegate_owner,
    standing_approval,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduledOutcome {
    Completed,
    TimedOut,
    Failed,
    /// Interrupted, so no end is confirmed.
    Unknown,
}

pub(crate) struct ScheduledRun {
    pub(crate) work: WorkId,
    pub(crate) started_at: Timestamp,
    pub(crate) completed_at: Timestamp,
    pub(crate) revision: u64,
    pub(crate) outcome: ScheduledOutcome,
}

pub(crate) struct ScheduledWork {
    pub(crate) id: WorkId,
    pub(crate) status: Status,
    /// A research or health check, which is held while new work is paused.
    pub(crate) check: bool,
    pub(crate) revision: u64,
    pub(crate) approved_at: Timestamp,
    pub(crate) next_due: Option<Timestamp>,
    pub(crate) reserved_at: Option<Timestamp>,
    pub(crate) runs: Vec<ScheduledRun>,
}

type Scheduled = (Vec<ScheduledWork>, Box<dyn AssistantNotebookWitness>);

impl Source {
    /// `None` means that this device has no current notebook enrollment. The
    /// notebook lock is released before the answer is sent.
    pub(crate) fn scheduled_work(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> Result<Option<Scheduled>, HostError> {
        if !record.is_active()
            || record.instance != self.instance.key
            || record.coordinator_node != self.instance.coordinator.node
            || record.coordinator_key != self.instance.coordinator.key_fingerprint
            || Timestamp::now() >= expires_at
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        require_delegate_owner(&self.remote, member)?;
        let scope = notebook_scope(record)?;
        // Opened before the snapshot, for which a missing notebook is an error.
        let Some(session) = Session::existing(&self.directory, scope)? else {
            return Ok(None);
        };
        // Writers need the lock which the session holds.
        let snapshot = Snapshot::capture(&self.directory)?;
        let mut enrolled = session
            .state
            .enrolled
            .iter()
            .filter(|row| row.device == member.device);
        let Some(selected) = enrolled.next() else {
            return Ok(None);
        };
        if enrolled.next().is_some() {
            return Err(HostError::Revoked);
        }
        let binding = notebook_binding(
            scope,
            selected.enrollment,
            &self.profile,
            self.identity,
            member,
            revision,
            expires_at,
        )?;
        if selected != &binding {
            return Ok(None);
        }
        let mut found = Vec::new();
        for entry in &session.state.agenda.entries {
            if entry.binding != binding {
                continue;
            }
            // The approval covers the plan, also of a detached schedule.
            if entry.approval != standing_approval(scope, &binding, &entry.plan)? {
                return Err(HostError::Revoked);
            }
            found.push(ScheduledWork {
                id: entry.plan.id.clone(),
                status: status(entry, &session.state.notes),
                check: matches!(
                    entry.plan.action,
                    Action::Research { .. }
                        | Action::SetupHealth { .. }
                        | Action::Briefing { .. }
                        | Action::Reflect { .. }
                        | Action::Survey { .. }
                ),
                revision: entry.revision,
                approved_at: entry.approved_at,
                next_due: entry.regular_due(),
                reserved_at: entry.reservation.as_ref().map(|row| row.reserved_at),
                runs: entry
                    .runs
                    .iter()
                    .map(|run| ScheduledRun {
                        work: run.work_id.clone(),
                        started_at: run.reservation.reserved_at,
                        completed_at: run.completed_at,
                        revision: run.reservation.revision,
                        outcome: outcome(&run.observation),
                    })
                    .collect(),
            });
        }
        snapshot.confirm(&self.directory)?;
        drop(session);
        Ok(Some((
            found,
            Box::new(Witness {
                source: self.clone(),
                snapshot,
                until: expires_at,
            }),
        )))
    }
}

/// Without its reviewed source a schedule never runs again, even before the
/// scheduler has stored that. A detached one keeps its source.
fn status(entry: &Entry, notes: &Notebook) -> Status {
    if entry.status.active() && !entry.source_live(notes) {
        Status::SourceChanged
    } else {
        entry.status
    }
}

fn outcome(observation: &Observation) -> ScheduledOutcome {
    match observation {
        Observation::Reminder
        | Observation::Measured(_)
        | Observation::Setup(_)
        | Observation::Wake(_)
        | Observation::Research(_) => ScheduledOutcome::Completed,
        Observation::Unavailable(Gap::Timeout) => ScheduledOutcome::TimedOut,
        Observation::Unavailable(Gap::Interrupted) => ScheduledOutcome::Unknown,
        Observation::Unavailable(
            Gap::Refused
            | Gap::Redirect
            | Gap::Gone
            | Gap::Unreachable
            | Gap::Unsupported
            | Gap::TooLarge
            | Gap::Stale
            | Gap::Untrusted
            | Gap::BudgetExhausted
            | Gap::PendingDomain
            | Gap::SourceWithdrawn,
        ) => ScheduledOutcome::Failed,
        // The result of one job is never a run.
        Observation::Step(_) => ScheduledOutcome::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use harw_knowledge::workbench::assistant::{AssistantScope, Author, NoteChange, NoteContent};
    use harw_ops::workbench::agenda::{Agenda, Binding, LinkChoice, Plan};
    use harw_types::{ContentDigest, DeviceId};
    use jiff::SignedDuration;

    use super::*;

    const TEXT: &str = "Buy a ticket.";

    fn content(text: &str) -> NoteContent {
        NoteContent {
            title: None,
            text: text.into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        }
    }

    #[test]
    fn only_a_detached_schedule_outlives_its_note_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = Timestamp::now();
        let limit = now.checked_add(SignedDuration::from_secs(7200))?;
        let mut notes = Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
            b"instance",
        )));
        let note = WorkId::try_from_str("trip")?;
        let create = NoteChange::Create {
            author: Author::Owner,
            content: content(TEXT),
        };
        let reviewed = notes.apply(&note, 0, create, now)?.note;
        let id = WorkId::try_from_str("one")?;
        let mut agenda = Agenda::default();
        agenda.register(
            Plan {
                id: id.clone(),
                source: reviewed.clone(),
                action: Action::Reminder,
                due_at: now.checked_add(SignedDuration::from_secs(3600))?,
                timezone: "UTC".into(),
                expires_at: limit,
                recurrence: None,
                quiet_hours: None,
            },
            &notes,
            Binding {
                device: DeviceId::try_from_str("phone")?,
                enrollment: 1,
                grant_revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"phone"),
            },
            ContentDigest::of(b"approval"),
            now,
            limit,
        )?;
        assert_eq!(
            status(agenda.find(&id).ok_or("entry")?, &notes),
            Status::Scheduled
        );
        let replace = NoteChange::Replace {
            content: content("Stay at home."),
        };
        let changed = notes.apply(&note, 1, replace, now)?.note;
        let entry = agenda.find(&id).ok_or("entry")?;
        assert_eq!(entry.status, Status::Scheduled);
        assert_eq!(status(entry, &notes), Status::SourceChanged);
        // An ended schedule keeps the way in which it ended.
        let mut ended = entry.clone();
        ended.stop(Status::Cancelled);
        assert_eq!(status(&ended, &notes), Status::Cancelled);

        agenda.resolve_links(Some((&reviewed, TEXT)), &changed, LinkChoice::Detach, now)?;
        let entry = agenda.find(&id).ok_or("entry")?;
        assert_eq!(status(entry, &notes), Status::Scheduled);
        Ok(())
    }

    #[test]
    fn an_interrupted_check_has_no_confirmed_end() {
        for (gap, expected) in [
            (Gap::Interrupted, ScheduledOutcome::Unknown),
            (Gap::Timeout, ScheduledOutcome::TimedOut),
            (Gap::Refused, ScheduledOutcome::Failed),
            (Gap::SourceWithdrawn, ScheduledOutcome::Failed),
        ] {
            assert_eq!(outcome(&Observation::Unavailable(gap)), expected);
        }
        assert_eq!(outcome(&Observation::Reminder), ScheduledOutcome::Completed);
    }
}
