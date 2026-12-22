//! Explicit remote sharing is independent of the minimal setup projection.
//! A notebook grant cannot modify schedules, grant access, or edit a source
//! while an active or pending job depends on its current revision.

use harw_knowledge::workbench::assistant::{Author, Note, NoteChange, NoteContent};
use harw_ops::workbench::agenda::{Action, Delta, Entry, Status};
use harw_protocol::uia::{
    ASSISTANT_WORKBENCH_PAGE as PAGE, AssistantNoteAuthor, AssistantNoteRow,
    AssistantScheduleKind as Kind, AssistantScheduleRow, AssistantScheduleStatus as StateLabel,
    AssistantWorkbenchAction as Request, AssistantWorkbenchRequest,
    AssistantWorkbenchResult as Reply,
};
use harw_session_host::{
    AssistantAdmission, AssistantWorkbenchProjection, AssistantWorkbenchProvider, HostError,
    uia_catalog::PersonalUiaRecord,
};
use harw_types::WorkId;
use jiff::Timestamp;

use super::{Fleet, Opened, Snapshot, Source, State, Witness, standing_approval};

impl AssistantWorkbenchProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantWorkbenchRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<AssistantWorkbenchProjection, HostError> {
        let source = self.0.get(admission.instance()).ok_or(HostError::Revoked)?;
        let opened = source.open(
            record,
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        )?;
        source.visit(
            opened,
            &request.action,
            request.sharing_revision,
            admission.expires_at(),
            attached,
        )
    }
}

impl Source {
    fn visit(
        &self,
        opened: Opened<'_>,
        action: &Request,
        requested: Option<std::num::NonZeroU64>,
        until: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<AssistantWorkbenchProjection, HostError> {
        let Opened {
            scope,
            binding,
            mut session,
            mut snapshot,
        } = opened;
        let permission = session
            .state
            .sharing
            .iter()
            .find(|share| share.binding == binding)
            .ok_or(HostError::Revoked)?;
        let sharing_revision = permission.revision;
        let writable = permission.writable;
        if requested.is_some_and(|revision| revision != sharing_revision)
            || (action.writes() && (!writable || requested.is_none()))
            || !attached()
        {
            return Err(HostError::Revoked);
        }
        let result = match action {
            Request::List {
                query,
                archived,
                offset,
            } => {
                let notes = session.state.notes.search(query, *archived);
                let mut visible = notes
                    .into_iter()
                    .filter(|note| !setup_note(note))
                    .skip(usize::from(*offset));
                let rows = visible
                    .by_ref()
                    .take(PAGE)
                    .map(|note| row(&session.state, note))
                    .collect::<Result<Vec<_>, _>>()?;
                Reply::Notes {
                    next_offset: visible.next().is_some().then_some(*offset + PAGE as u16),
                    rows,
                }
            }
            Request::Get { id } => {
                let key = WorkId::try_from_str(id).map_err(|_| HostError::NotFound)?;
                let note = session
                    .state
                    .notes
                    .get(&key)
                    .filter(|note| !setup_note(note))
                    .ok_or(HostError::NotFound)?;
                let content = note.current.content.as_ref().ok_or(HostError::NotFound)?;
                Reply::Note {
                    note: row(&session.state, note)?,
                    text: content.text.clone(),
                }
            }
            Request::Scheduled { offset } => {
                let mut visible = session
                    .state
                    .agenda
                    .entries
                    .iter()
                    .filter(|entry| entry.binding == binding)
                    .skip(usize::from(*offset));
                let rows = visible
                    .by_ref()
                    .take(PAGE)
                    .map(|entry| {
                        if entry.approval != standing_approval(scope, &binding, &entry.plan)? {
                            return Err(HostError::Revoked);
                        }
                        schedule(entry)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Reply::Scheduled {
                    next_offset: visible.next().is_some().then_some(*offset + PAGE as u16),
                    rows,
                }
            }
            Request::Save { id, expected, text } => {
                let content = NoteContent {
                    title: None,
                    text: text.clone(),
                    tags: vec![],
                    checklist: vec![],
                };
                let change = if *expected == 0 {
                    NoteChange::Create {
                        author: Author::Owner,
                        content,
                    }
                } else {
                    NoteChange::Replace { content }
                };
                change_note(&mut session.state, id, *expected, change)?
            }
            Request::Delete { id, expected } => {
                change_note(&mut session.state, id, *expected, NoteChange::Delete)?
            }
        };
        if matches!(&result, Reply::Saved { replay: false, .. }) {
            session.save_guarded(until, None, || {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            })?;
            snapshot = Snapshot::capture(&self.directory)?;
        }
        snapshot.confirm(&self.directory)?;
        if !attached() || Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok(AssistantWorkbenchProjection {
            sharing_revision,
            writable,
            result,
            witness: Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        })
    }
}

/// Setup receipts can be viewed only through their redacted channel. A
/// later owner edit must not cause the original receipt to become public.
pub(super) fn setup_note(note: &Note) -> bool {
    note.id.as_str().starts_with("setup-")
        || matches!(note.current.author, Author::Setup { .. })
        || note
            .history
            .iter()
            .any(|revision| matches!(revision.author, Author::Setup { .. }))
}

pub(super) fn protected(state: &State, note: &Note) -> bool {
    note.current.archived
        || !matches!(note.current.author, Author::Owner)
        || note.current.content.as_ref().is_none_or(|body| {
            body.title.is_some() || !body.tags.is_empty() || !body.checklist.is_empty()
        })
        || state.agenda.entries.iter().any(|row| {
            row.plan.source.id == note.id
                && (row.status.active() || row.wake().is_some() || row.reservation.is_some())
        })
}

fn row(state: &State, note: &Note) -> Result<AssistantNoteRow, HostError> {
    let current = &note.current;
    let author = match &current.author {
        Author::Owner => AssistantNoteAuthor::Owner,
        Author::Assistant { .. } => AssistantNoteAuthor::Assistant,
        Author::Setup { .. } => return Err(HostError::NotFound),
    };
    let body = current.content.as_ref().ok_or(HostError::NotFound)?;
    Ok(AssistantNoteRow {
        id: note.id.as_str().to_owned(),
        revision: current.revision,
        title: body.title.clone(),
        excerpt: body.text.chars().take(80).collect(),
        author,
        updated_at: current.at,
        archived: current.archived,
        pinned: current.pinned,
        protected: protected(state, note),
    })
}

fn change_note(
    state: &mut State,
    id: &str,
    expected: u64,
    change: NoteChange,
) -> Result<Reply, HostError> {
    let key = WorkId::try_from_str(id).map_err(|_| HostError::NotFound)?;
    let previous = state.notes.get(&key);
    if id.starts_with("setup-") || previous.is_some_and(setup_note) {
        return Err(HostError::NotFound);
    }
    let current_revision = previous.map(|note| note.current.revision);
    if previous.is_some_and(|note| {
        note.current.content.is_some()
            && note.current.revision == expected
            && protected(state, note)
    }) {
        return Ok(Reply::Protected { id: id.to_owned() });
    }
    let deleted = previous.is_some_and(|note| note.current.content.is_none());
    match state.notes.apply(&key, expected, change, Timestamp::now()) {
        Ok(receipt) => Ok(Reply::Saved {
            id: id.to_owned(),
            revision: receipt.note.revision,
            current_revision: receipt.current_revision,
            replay: receipt.replay,
            deleted: receipt.deleted,
        }),
        Err(_) if current_revision.unwrap_or_default() != expected || deleted => {
            Ok(Reply::Conflict {
                id: id.to_owned(),
                current_revision,
            })
        }
        Err(_) => Err(HostError::Denied("Notebook edit unavailable".into())),
    }
}

pub(super) fn schedule(entry: &Entry) -> Result<AssistantScheduleRow, HostError> {
    let kind = match &entry.plan.action {
        Action::Reminder => Kind::Reminder,
        Action::SetupHealth { .. } => Kind::SetupHealth,
        Action::Research { .. } => Kind::Research,
        Action::PersonaAnniversary { .. } => Kind::PersonaAnniversary,
    };
    let status = match entry.status {
        Status::Scheduled => StateLabel::Scheduled,
        Status::Paused => StateLabel::Paused,
        Status::Cancelled => StateLabel::Cancelled,
        Status::Finished => StateLabel::Finished,
        Status::Expired => StateLabel::Expired,
        Status::SourceChanged => StateLabel::SourceChanged,
        Status::Revoked => StateLabel::Revoked,
    };
    let last = entry.runs.last();
    let last_change = last.and_then(|run| match run.delta {
        Some(Delta::Changed | Delta::Appeared | Delta::Removed) => Some(true),
        Some(Delta::Unchanged) => Some(false),
        _ => None,
    });
    Ok(AssistantScheduleRow {
        id: entry.plan.id.as_str().to_owned(),
        revision: entry.revision,
        kind,
        status,
        next_due: entry.next_due,
        expires_at: entry.plan.expires_at,
        time_zone: entry.plan.timezone.clone(),
        runs: u16::try_from(entry.runs.len()).map_err(|_| HostError::Revoked)?,
        last_run_at: last.map(|run| run.completed_at),
        last_change,
    })
}

#[cfg(test)]
pub(crate) fn workbench_fixture(
    home: &std::path::Path,
    target: &crate::personal_uia_grant::Target,
    action: Request,
    sharing_revision: Option<std::num::NonZeroU64>,
    attached: &dyn Fn() -> bool,
) -> Result<AssistantWorkbenchProjection, HostError> {
    use crate::personal_uia_workbench::authorized_owner;
    use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
    use std::sync::Arc;
    authorized_owner(home, target, None, |owner| {
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: AssistantInstanceRef {
                key: owner.record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: owner.record.coordinator_node.clone(),
                    key_fingerprint: owner.record.coordinator_key,
                    epoch: owner.epoch,
                },
            },
            directory: Arc::new(owner.dir.try_clone()?),
        };
        let request = AssistantWorkbenchRequest {
            instance: source.instance.clone(),
            definition: owner.record.definition.clone(),
            config_revision: owner.record.config_revision,
            grant_revision: owner.grant.revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| HostError::Revoked)?;
        let opened = source.open(
            owner.record,
            target.member(),
            owner.grant.revision,
            owner.grant.expires_at,
        )?;
        source.visit(
            opened,
            &request.action,
            sharing_revision,
            owner.grant.expires_at,
            attached,
        )
    })
}
