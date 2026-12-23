//! Schedule changes are staged on the private notebook instance opened for
//! this visit. A preview or failed guard discards that instance. Only Apply
//! can publish, via the same encrypted atomic commit as the local operator.

use super::super::RejectedChange;
use harw_ops::workbench::agenda::{
    Action as Task, Binding, Control, Entry, Notification, Plan, Status,
};
use harw_protocol::uia::{
    ASSISTANT_SCHEDULING_PAGE as PAGE, ASSISTANT_SCHEDULING_REVIEW_SECS,
    AssistantScheduleChange as Change, AssistantScheduleRow, AssistantSchedulingAction as Action,
    AssistantSchedulingReply, AssistantSchedulingRequest, AssistantSchedulingResult as Reply,
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantSchedulingProvider, HostError,
    uia_catalog::PersonalUiaRecord,
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::{Fleet, Opened, Snapshot, Source, State, Witness, notebook, standing_approval};

type Projection = (AssistantSchedulingReply, Box<dyn AssistantNotebookWitness>);

impl AssistantSchedulingProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantSchedulingRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self.0.get(admission.instance()).ok_or(HostError::Revoked)?;
        let opened = source.open(
            record,
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        )?;
        source.scheduling(opened, record, request, admission.expires_at(), attached)
    }
}

/// A run or one step of it is reserved, or its publication is pending.
pub(super) fn occupied(entry: &Entry) -> bool {
    entry.reservation.is_some()
        || entry
            .runs
            .iter()
            .any(|run| run.inbox == Notification::Pending)
}

/// Also while a requested run is open. No device may change the schedule then.
pub(super) fn busy(entry: &Entry) -> bool {
    entry.run_requested() || occupied(entry)
}

fn view(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    offset: u16,
) -> Result<Reply, HostError> {
    let mut entries = state
        .agenda
        .entries
        .iter()
        .filter(|row| &row.binding == binding && !row.plan.thinks() && !row.plan.surveys())
        .skip(usize::from(offset));
    let mut rows = Vec::new();
    let mut occupied = Vec::new();
    for entry in entries.by_ref().take(PAGE) {
        if entry.approval != standing_approval(scope, binding, &entry.plan)? {
            return Err(HostError::Revoked);
        }
        let row = notebook::schedule(entry)?;
        if busy(entry) {
            occupied.push(row.id.clone())
        }
        rows.push(row);
    }
    Ok(Reply::View {
        rows,
        busy: occupied,
        next_offset: entries.next().is_some().then_some(offset + PAGE as u16),
    })
}

struct Staged {
    row: AssistantScheduleRow,
    message: Option<String>,
    deadline: Timestamp,
}

fn stage(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    change: &Change,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<Staged, RejectedChange> {
    let id = WorkId::try_from_str(change.id()).map_err(|_| RejectedChange::Protected)?;
    let mut deadline = expires_at;
    let message = match change {
        Change::Remind {
            note,
            note_revision,
            due_at,
            time_zone,
            expires_at: end,
            ..
        } => {
            if state.agenda.find(&id).is_some() {
                return Err(RejectedChange::Conflict);
            }
            if *due_at <= now || *end > expires_at {
                return Err(RejectedChange::Protected);
            }
            deadline = deadline.min(*due_at);
            let key = WorkId::try_from_str(note).map_err(|_| RejectedChange::Protected)?;
            let note = state.notes.get(&key).ok_or(RejectedChange::Conflict)?;
            if notebook::setup_note(note) || notebook::protected(state, note) {
                return Err(RejectedChange::Protected);
            }
            let source = note
                .source()
                .filter(|source| source.revision == *note_revision)
                .ok_or(RejectedChange::Conflict)?;
            let body = state
                .notes
                .resolve(&source)
                .ok_or(RejectedChange::Conflict)?;
            if body.text.trim().is_empty() || harw_memory::facts::redact(&body.text) != body.text {
                return Err(RejectedChange::Protected);
            }
            let message = body.text.clone();
            let plan = Plan {
                id: id.clone(),
                source,
                action: Task::Reminder,
                due_at: *due_at,
                timezone: time_zone.clone(),
                expires_at: *end,
                recurrence: None,
                quiet_hours: None,
            };
            let approval =
                standing_approval(scope, binding, &plan).map_err(|_| RejectedChange::Protected)?;
            // Only after every protection check has seen the unchanged agenda.
            state.make_room(1, now);
            if !state
                .agenda
                .register(
                    plan,
                    &state.notes,
                    binding.clone(),
                    approval,
                    now,
                    expires_at,
                )
                .map_err(|_| RejectedChange::Protected)?
            {
                return Err(RejectedChange::Conflict);
            }
            state
                .scheduling
                .iter_mut()
                .find(|row| &row.binding == binding)
                .ok_or(RejectedChange::Protected)?
                .reminders
                .push(id.clone());
            Some(message)
        }
        Change::Pause { expected, .. }
        | Change::Cancel { expected, .. }
        | Change::Snooze { expected, .. } => {
            let row = state
                .agenda
                .find_mut(&id)
                .filter(|row| &row.binding == binding && !row.plan.thinks() && !row.plan.surveys())
                .ok_or(RejectedChange::Conflict)?;
            if row.revision != *expected {
                return Err(RejectedChange::Conflict);
            }
            // No JobStore, trigger, or publication can be touched through
            // this restricted path. Its local counterpart owns those fences.
            if busy(row)
                || now >= row.plan.expires_at
                || row.plan.expires_at > expires_at
                || row.approval
                    != standing_approval(scope, binding, &row.plan)
                        .map_err(|_| RejectedChange::Protected)?
                || !row.source_live(&state.notes)
            {
                return Err(RejectedChange::Protected);
            }
            deadline = deadline.min(row.plan.expires_at);
            let control = match change {
                Change::Pause { .. } => Control::Pause,
                Change::Cancel { .. } => Control::Cancel,
                Change::Snooze { due_at, .. } if row.status == Status::Scheduled => {
                    deadline = deadline.min(*due_at);
                    Control::Snooze(*due_at)
                }
                _ => return Err(RejectedChange::Protected),
            };
            row.control(*expected, control, now)
                .map_err(|_| RejectedChange::Protected)?;
            None
        }
    };
    let entry = state.agenda.find(&id).ok_or(RejectedChange::Conflict)?;
    let row = notebook::schedule(entry).map_err(|_| RejectedChange::Protected)?;
    Ok(Staged {
        row,
        message,
        deadline,
    })
}

impl Source {
    fn scheduling(
        &self,
        opened: Opened<'_>,
        record: &PersonalUiaRecord,
        request: &AssistantSchedulingRequest,
        expires_at: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        let Opened {
            mut session,
            mut snapshot,
            binding,
            scope,
        } = opened;
        let grant = session
            .state
            .scheduling
            .iter()
            .find(|grant| grant.binding == binding)
            .ok_or(HostError::Revoked)?;
        let checked_at = Timestamp::now();
        if request.instance != self.instance
            || request.config_revision != record.config_revision
            || request.definition != record.definition
            || !record.is_active()
            || checked_at >= expires_at
            || !grant.covers(record.config_revision)
            || request.grant_revision != binding.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != grant.revision)
            || !attached()
        {
            return Err(HostError::Revoked);
        }
        let sharing_revision = grant.revision;
        let notebook_revision = grant.notebook_revision;
        let key = Zeroizing::new(grant.key);
        let mut until = expires_at;
        let result = match &request.action {
            Action::Inspect { offset } => view(&session.state, scope, &binding, *offset)?,
            Action::Preview { change } | Action::Apply { change, .. } => {
                match stage(
                    &mut session.state,
                    scope,
                    &binding,
                    change,
                    checked_at,
                    expires_at,
                ) {
                    Err(RejectedChange::Protected) => Reply::Protected,
                    Err(RejectedChange::Conflict) => Reply::Conflict,
                    Ok(staged) => {
                        let deadline = checked_at
                            .checked_add(SignedDuration::from_secs(
                                ASSISTANT_SCHEDULING_REVIEW_SECS,
                            ))
                            .map_err(|_| HostError::Revoked)?
                            .min(staged.deadline);
                        let approval = |until: Timestamp| -> Result<String, HostError> {
                            let approved = Zeroizing::new(
                                serde_json::to_vec(&(
                                    "harw.personal-uia.scheduling.review/v1",
                                    scope,
                                    &binding,
                                    &request.instance,
                                    &request.definition,
                                    request.config_revision,
                                    sharing_revision,
                                    notebook_revision,
                                    change,
                                    &staged.row,
                                    &staged.message,
                                    until,
                                ))
                                .map_err(|_| HostError::Revoked)?,
                            );
                            Ok(blake3::keyed_hash(&key, &approved).to_hex().to_string())
                        };
                        if let Action::Apply {
                            review,
                            review_until,
                            ..
                        } = &request.action
                        {
                            if *review_until <= checked_at
                                || *review_until > deadline
                                || !bool::from(
                                    review.as_bytes().ct_eq(approval(*review_until)?.as_bytes()),
                                )
                            {
                                return Err(HostError::Revoked);
                            }
                            Reply::Applied { row: staged.row }
                        } else {
                            until = deadline;
                            Reply::Review {
                                review: approval(until)?,
                                review_until: until,
                                message: staged.message,
                            }
                        }
                    }
                }
            }
        };
        let reply = AssistantSchedulingReply {
            instance: self.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: binding.grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable: true,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if matches!(&reply.result, Reply::Applied { .. }) {
            let Action::Apply { review_until, .. } = &request.action else {
                return Err(HostError::Revoked);
            };
            session.save_guarded(*review_until, None, || {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            })?;
            snapshot = Snapshot::capture(&self.directory)?;
        }
        self.current()?;
        snapshot.confirm(&self.directory)?;
        if !attached() || Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok((
            reply,
            Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        ))
    }
}

#[cfg(test)]
pub(crate) fn scheduling_fixture(
    home: &std::path::Path,
    target: &crate::personal_uia_grant::Target,
    sharing_revision: Option<std::num::NonZeroU64>,
    action: harw_protocol::uia::AssistantSchedulingAction,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
    super::super::authorized_owner(home, target, None, |owner| {
        let instance = AssistantInstanceRef {
            key: owner.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: owner.record.coordinator_node.clone(),
                key_fingerprint: owner.record.coordinator_key,
                epoch: owner.epoch,
            },
        };
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: instance.clone(),
            directory: std::sync::Arc::new(owner.dir.try_clone()?),
        };
        let request = AssistantSchedulingRequest {
            instance,
            definition: owner.record.definition.clone(),
            config_revision: owner.record.config_revision,
            grant_revision: owner.grant.revision,
            sharing_revision,
            action,
        };
        let opened = source.open(
            owner.record,
            target.member(),
            owner.grant.revision,
            owner.grant.expires_at,
        )?;
        source.scheduling(
            opened,
            owner.record,
            &request,
            owner.grant.expires_at,
            attached,
        )
    })
}

#[cfg(test)]
mod tests {
    use harw_knowledge::workbench::assistant::{
        AssistantScope, Author, NoteChange, NoteContent, Notebook,
    };
    use harw_ops::workbench::agenda::{Agenda, LinkChoice};
    use harw_types::DeviceId;

    use super::*;

    #[test]
    fn a_detached_reminder_stays_controllable() -> Result<(), Box<dyn std::error::Error>> {
        const TEXT: &str = "Buy a ticket.";
        let scope = ContentDigest::of(b"instance");
        let now = Timestamp::now();
        let limit = now.checked_add(SignedDuration::from_secs(7200))?;
        let due_at = now.checked_add(SignedDuration::from_secs(3600))?;
        let binding = Binding {
            device: DeviceId::try_from_str("phone")?,
            enrollment: 1,
            grant_revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"phone"),
        };
        let content = |text: &str| NoteContent {
            title: None,
            text: text.into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        };
        let mut state = State {
            notes: Notebook::new(AssistantScope::from_catalog_digest(scope)),
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda: Agenda::default(),
            enrolled: vec![binding.clone()],
            sharing: Vec::new(),
            planning: Vec::new(),
            scheduling: Vec::new(),
            diagnosis: Default::default(),
            watches: Vec::new(),
        };
        let note = WorkId::try_from_str("trip")?;
        let create = NoteChange::Create {
            author: Author::Owner,
            content: content(TEXT),
        };
        let reviewed = state.notes.apply(&note, 0, create, now)?.note;
        let plan = Plan {
            id: WorkId::try_from_str("one")?,
            source: reviewed.clone(),
            action: Task::Reminder,
            due_at,
            timezone: "UTC".into(),
            expires_at: limit,
            recurrence: None,
            quiet_hours: None,
        };
        let approval = standing_approval(scope, &binding, &plan)?;
        state
            .agenda
            .register(plan, &state.notes, binding.clone(), approval, now, limit)?;
        let replace = NoteChange::Replace {
            content: content("Stay at home."),
        };
        let changed = state.notes.apply(&note, 1, replace, now)?.note;

        let pause = Change::Pause {
            id: "one".into(),
            expected: 1,
        };
        assert!(matches!(
            stage(&mut state, scope, &binding, &pause, now, limit),
            Err(RejectedChange::Protected)
        ));
        state
            .agenda
            .resolve_links(Some((&reviewed, TEXT)), &changed, LinkChoice::Detach, now)?;
        assert!(stage(&mut state, scope, &binding, &pause, now, limit).is_ok());
        let cancel = Change::Cancel {
            id: "one".into(),
            expected: 2,
        };
        assert!(stage(&mut state, scope, &binding, &cancel, now, limit).is_ok());
        assert!(
            state
                .agenda
                .entries
                .iter()
                .all(|row| row.status == Status::Cancelled)
        );
        Ok(())
    }
}
