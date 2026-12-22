//! Explicit remote sharing is independent of the minimal setup projection.
//! A notebook grant cannot create, resume or widen a schedule and grants no
//! access.
//!
//! The first notebook version edits plain owner notes only, and never while a
//! schedule depends on the current revision. The second one edits complete
//! owner notes. It stops or keeps linked schedules of the same enrollment in
//! the same encrypted commit, but only after an explicit choice, and it never
//! touches a job, trigger or publication.

use std::{collections::HashMap, fs::File, path::Path, sync::Arc};

use harw_knowledge::workbench::assistant::{
    Author, ChecklistItem, Note, NoteChange, NoteContent,
    link::{Kind as LinkKind, Source as LinkSource, State as LinkState, Target as LinkTarget},
};
use harw_ops::workbench::agenda::{
    Action, Binding, Delta, Entry, LinkChoice, Notification, Question, Status,
};
use harw_protocol::uia::{
    ASSISTANT_DOMAIN_REVIEW_SECS, ASSISTANT_NOTE_RELATIONS, ASSISTANT_NOTE_SCHEDULES,
    ASSISTANT_NOTEBOOK2_PAGE, ASSISTANT_WORKBENCH_PAGE as PAGE, AssistantAutomationKind,
    AssistantAutomationStatus, AssistantChecklistItem, AssistantInstanceRef,
    AssistantLinkedSchedule, AssistantNoteAuthor, AssistantNoteContent, AssistantNoteLink,
    AssistantNoteLinkKind, AssistantNoteLinkState, AssistantNoteRelation,
    AssistantNoteRelationKind, AssistantNoteRow, AssistantNotebook2Action as FullAction,
    AssistantNotebook2Change, AssistantNotebook2Edit as Edit, AssistantNotebook2Reply,
    AssistantNotebook2Request, AssistantNotebook2Result as FullReply, AssistantNotebook2Row,
    AssistantScheduleChoice, AssistantScheduleKind as Kind, AssistantScheduleRow,
    AssistantScheduleStatus as StateLabel, AssistantWorkbenchAction as Request,
    AssistantWorkbenchRequest, AssistantWorkbenchResult as Reply, DefinitionRef,
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebook2Provider, AssistantNotebookWitness,
    AssistantWorkbenchProjection, AssistantWorkbenchProvider, HostError, SessionHost,
    membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::super::{
    commands::{AppliedNote, StageError, StagedNote, stage_note},
    links::{self, Sight},
};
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
                    // The first notebook version cannot represent wakes.
                    .filter(|entry| {
                        entry.binding == binding && !entry.plan.thinks() && !entry.plan.surveys()
                    })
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
        || state.agenda.linked(&note.id).next().is_some()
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
        // The first notebook version has no word for these kinds.
        Action::Briefing { .. } | Action::Reflect { .. } | Action::Survey { .. } => {
            return Err(HostError::Revoked);
        }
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

type Projection = (AssistantNotebook2Reply, Box<dyn AssistantNotebookWitness>);

/// The complete notebook. Its key exists only in this process, so a restart
/// ends every open review.
struct Notebook2 {
    key: Zeroizing<[u8; 32]>,
    sources: HashMap<AssistantInstanceRef, Source>,
}

impl AssistantNotebook2Provider for Notebook2 {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantNotebook2Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::Revoked)?;
        let opened = source.open(
            record,
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        )?;
        source.notebook2(
            opened,
            record,
            admission.member(),
            request,
            &self.key,
            admission.expires_at(),
            attached,
        )
    }
}

impl Source {
    pub(crate) fn install_notebook2(
        host: &SessionHost,
        home: &Path,
        remote: &Path,
        pinned: &File,
        profile: &str,
        instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
    ) -> Result<(), HostError> {
        let mut sources = HashMap::new();
        let identity = super::identity(pinned)?;
        for (instance, directory) in instances {
            let source = Source {
                home: home.to_owned(),
                remote: remote.to_owned(),
                profile: profile.to_owned(),
                identity,
                instance: instance.clone(),
                directory,
            };
            if sources.insert(instance, source).is_some() {
                return Err(HostError::Revoked);
            }
        }
        let mut key = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut key[..]).map_err(|_| super::super::unavailable())?;
        host.install_persistent_uia_notebook2(Arc::new(Notebook2 { key, sources }))
    }

    #[allow(clippy::too_many_arguments)] // One admitted request with its fixed trust inputs.
    fn notebook2(
        &self,
        opened: Opened<'_>,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        request: &AssistantNotebook2Request,
        key: &[u8; 32],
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
        let share = session
            .state
            .sharing
            .iter()
            .find(|share| share.binding == binding)
            .ok_or(HostError::Revoked)?;
        let sharing_revision = share.revision;
        let writable = share.writable;
        let checked_at = Timestamp::now();
        if request.instance != self.instance
            || request.definition != record.definition
            || request.config_revision != record.config_revision
            || request.grant_revision != binding.grant_revision
            || !record.is_active()
            || checked_at >= expires_at
            || request
                .sharing_revision
                .is_some_and(|revision| revision != sharing_revision)
            || (matches!(
                request.action,
                FullAction::Preview { .. } | FullAction::Apply { .. }
            ) && !writable)
            || !attached()
        {
            return Err(HostError::Revoked);
        }
        let seal = Seal {
            key,
            scope,
            binding: &binding,
            instance: &request.instance,
            definition: &request.definition,
            config_revision: request.config_revision,
            sharing_revision,
        };
        let (result, until) = match &request.action {
            FullAction::List { .. } | FullAction::Get { .. } | FullAction::Relations { .. } => {
                let sight = Sight {
                    home: &self.home,
                    remote: &self.remote,
                    directory: &self.directory,
                    profile: &self.profile,
                    record,
                    member,
                    binding: &binding,
                    epoch: self.instance.coordinator.epoch,
                };
                // For this answer only. A read never saves the notebook.
                links::look(&sight, &mut session.state);
                let state = &session.state;
                (
                    read(state, scope, &binding, writable, key, &request.action)?,
                    expires_at,
                )
            }
            FullAction::Preview { change } => decide(
                &mut session.state,
                &seal,
                change,
                None,
                checked_at,
                expires_at,
            )?,
            FullAction::Apply {
                change,
                review,
                review_until,
            } => decide(
                &mut session.state,
                &seal,
                change,
                Some((review.as_str(), *review_until)),
                checked_at,
                expires_at,
            )?,
        };
        let reply = AssistantNotebook2Reply {
            instance: self.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: binding.grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable,
            result,
        };
        // An answer the peer would refuse must not follow a commit.
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if let (FullReply::Applied { replay: false, .. }, FullAction::Apply { review_until, .. }) =
            (&reply.result, &request.action)
        {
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

/// Everything a review stays bound to besides the exact change.
struct Seal<'a> {
    key: &'a [u8; 32],
    scope: ContentDigest,
    binding: &'a Binding,
    instance: &'a AssistantInstanceRef,
    definition: &'a DefinitionRef,
    config_revision: std::num::NonZeroU64,
    sharing_revision: std::num::NonZeroU64,
}

impl Seal<'_> {
    fn review(
        &self,
        change: &AssistantNotebook2Change,
        linked: &[AssistantLinkedSchedule],
        until: Timestamp,
    ) -> Result<String, HostError> {
        let reviewed = Zeroizing::new(
            serde_json::to_vec(&(
                "harw.personal-uia.notebook2.review/v1",
                self.scope,
                self.binding,
                self.instance,
                self.definition,
                self.config_revision,
                self.sharing_revision,
                change,
                linked,
                until,
            ))
            .map_err(|_| HostError::Revoked)?,
        );
        Ok(blake3::keyed_hash(self.key, &reviewed).to_hex().to_string())
    }
}

/// The schedules of this enrollment that a change of the note would affect.
struct Linked {
    own: Vec<AssistantLinkedSchedule>,
    /// A schedule of another enrollment or more rows than one reply can
    /// carry. The peer only learns that it cannot edit the note.
    locked: bool,
}

fn busy(entry: &Entry) -> bool {
    entry.reservation.is_some()
        || entry
            .runs
            .iter()
            .any(|run| run.inbox == Notification::Pending)
}

fn linked(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    note: &WorkId,
) -> Result<Linked, HostError> {
    let mut own = Vec::new();
    let mut locked = false;
    for entry in state.agenda.linked(note) {
        if &entry.binding != binding {
            locked = true;
            continue;
        }
        if entry.approval != standing_approval(scope, binding, &entry.plan)? {
            return Err(HostError::Revoked);
        }
        if own.len() == ASSISTANT_NOTE_SCHEDULES {
            locked = true;
            break;
        }
        own.push(AssistantLinkedSchedule {
            id: entry.plan.id.as_str().to_owned(),
            revision: entry.revision,
            kind: match &entry.plan.action {
                Action::Reminder => AssistantAutomationKind::Reminder,
                Action::SetupHealth { .. } => AssistantAutomationKind::SetupHealth,
                Action::Research { .. } => AssistantAutomationKind::Research,
                Action::PersonaAnniversary { .. } => AssistantAutomationKind::PersonaAnniversary,
                Action::Briefing { .. } => AssistantAutomationKind::Briefing,
                Action::Reflect {
                    about: Question::Goal { .. },
                    ..
                } => AssistantAutomationKind::GoalRevisit,
                Action::Reflect { .. } => AssistantAutomationKind::Reflect,
                Action::Survey { .. } => AssistantAutomationKind::Survey,
            },
            status: match entry.status {
                Status::Scheduled => AssistantAutomationStatus::Scheduled,
                Status::Paused => AssistantAutomationStatus::Paused,
                Status::Cancelled => AssistantAutomationStatus::Cancelled,
                Status::Finished => AssistantAutomationStatus::Finished,
                Status::Expired => AssistantAutomationStatus::Expired,
                Status::SourceChanged if entry.source_forgotten(&state.notes) => {
                    AssistantAutomationStatus::SourceForgotten
                }
                Status::SourceChanged => AssistantAutomationStatus::SourceChanged,
                Status::Revoked => AssistantAutomationStatus::Revoked,
            },
            next_due: entry.next_due,
            busy: busy(entry),
        });
    }
    Ok(Linked { own, locked })
}

fn link_state(state: LinkState) -> AssistantNoteLinkState {
    match state {
        LinkState::Current => AssistantNoteLinkState::Current,
        LinkState::NeedsReview => AssistantNoteLinkState::NeedsReview,
        LinkState::Withdrawn => AssistantNoteLinkState::Withdrawn,
    }
}

/// The links of a note without any name. The target is an opaque value that
/// ends with this process, so it only tells two links apart. Links to other
/// notes are answered by `related`.
fn wire_links(
    note: &Note,
    key: &[u8; 32],
    scope: ContentDigest,
) -> Result<Vec<AssistantNoteLink>, HostError> {
    let mut rows = Vec::new();
    for link in &note.links {
        let kind = match link.kind {
            LinkKind::Note => continue,
            LinkKind::Memory => AssistantNoteLinkKind::Memory,
            LinkKind::Job => AssistantNoteLinkKind::Job,
            LinkKind::Goal => AssistantNoteLinkKind::Goal,
            LinkKind::Task => AssistantNoteLinkKind::Task,
            LinkKind::Evidence => AssistantNoteLinkKind::Evidence,
        };
        let target = link
            .target
            .as_ref()
            .map(|target| {
                let named =
                    serde_json::to_vec(&("harw.personal-uia.notebook2.link/v1", scope, target))
                        .map(Zeroizing::new)
                        .map_err(|_| HostError::Revoked)?;
                let hash = blake3::keyed_hash(key, &named).to_hex();
                Ok::<_, HostError>(hash.chars().take(16).collect::<String>())
            })
            .transpose()?;
        // A run has no revisions of its own.
        let pinned = target.is_some() && link.kind != LinkKind::Evidence;
        rows.push(AssistantNoteLink {
            kind,
            revision: pinned.then_some(link.revision),
            current_revision: link.current.filter(|_| target.is_some()),
            target,
            state: link_state(link.state()),
        });
    }
    Ok(rows)
}

fn worst(links: &[AssistantNoteLink]) -> Option<AssistantNoteLinkState> {
    links
        .iter()
        .map(|link| link.state)
        .max_by_key(|state| *state as u8)
}

/// Notes this note links to, and the notes and research topics that link to
/// it. Only on request, because it searches the whole notebook.
fn related(state: &State, id: &str) -> Result<FullReply, HostError> {
    let key = WorkId::try_from_str(id).map_err(|_| HostError::NotFound)?;
    let note = state
        .notes
        .get(&key)
        .filter(|note| !setup_note(note) && note.current.content.is_some())
        .ok_or(HostError::NotFound)?;
    // A setup receipt keeps its own channel and is not even named here.
    let shown = |id: &WorkId| {
        !id.as_str().starts_with("setup-")
            && state.notes.get(id).is_none_or(|note| !setup_note(note))
    };
    let mut rows = Vec::new();
    let mut removed = 0_u16;
    for link in note.links.iter().filter(|link| link.kind == LinkKind::Note) {
        match &link.target {
            Some(LinkTarget::Note { id }) if shown(id) => rows.push(AssistantNoteRelation {
                kind: AssistantNoteRelationKind::Note,
                id: id.as_str().to_owned(),
                incoming: false,
                state: link_state(link.state()),
            }),
            Some(_) => {}
            None => removed += 1,
        }
    }
    for (source, linked) in state.notes.pointing_to(&key) {
        let (kind, id) = match source {
            LinkSource::Note(id) if !shown(&id) => continue,
            LinkSource::Note(id) => (AssistantNoteRelationKind::Note, id),
            LinkSource::Topic(id) => (AssistantNoteRelationKind::Topic, id),
        };
        rows.push(AssistantNoteRelation {
            kind,
            id: id.as_str().to_owned(),
            incoming: true,
            state: link_state(linked),
        });
    }
    let more = rows.len() > ASSISTANT_NOTE_RELATIONS;
    rows.truncate(ASSISTANT_NOTE_RELATIONS);
    Ok(FullReply::Relations {
        id: id.to_owned(),
        rows,
        removed,
        more,
    })
}

fn full_row(
    note: &Note,
    linked: &Linked,
    link_state: Option<AssistantNoteLinkState>,
    writable: bool,
) -> Result<AssistantNotebook2Row, HostError> {
    let current = &note.current;
    let author = match &current.author {
        Author::Owner => AssistantNoteAuthor::Owner,
        Author::Assistant { .. } => AssistantNoteAuthor::Assistant,
        Author::Setup { .. } => return Err(HostError::NotFound),
    };
    let body = current.content.as_ref().ok_or(HostError::NotFound)?;
    let count = |rows: usize| u16::try_from(rows).map_err(|_| HostError::Revoked);
    Ok(AssistantNotebook2Row {
        id: note.id.as_str().to_owned(),
        revision: current.revision,
        title: body.title.clone(),
        excerpt: body.text.chars().take(80).collect(),
        tags: body.tags.clone(),
        checklist_total: count(body.checklist.len())?,
        checklist_done: count(body.checklist.iter().filter(|item| item.done).count())?,
        author,
        updated_at: current.at,
        archived: current.archived,
        pinned: current.pinned,
        editable: writable && matches!(current.author, Author::Owner) && !linked.locked,
        schedules: count(linked.own.len())?,
        link_state,
    })
}

fn read(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    writable: bool,
    key: &[u8; 32],
    action: &FullAction,
) -> Result<FullReply, HostError> {
    match action {
        FullAction::List {
            query,
            archived,
            offset,
        } => {
            let mut visible = state
                .notes
                .search(query, *archived)
                .into_iter()
                .filter(|note| !setup_note(note))
                .skip(usize::from(*offset));
            let rows = visible
                .by_ref()
                .take(ASSISTANT_NOTEBOOK2_PAGE)
                .map(|note| {
                    let links = worst(&wire_links(note, key, scope)?);
                    let linked = linked(state, scope, binding, &note.id)?;
                    full_row(note, &linked, links, writable)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(FullReply::Notes {
                next_offset: visible
                    .next()
                    .is_some()
                    .then_some(*offset + ASSISTANT_NOTEBOOK2_PAGE as u16),
                rows,
            })
        }
        FullAction::Get { id } => {
            let name = WorkId::try_from_str(id).map_err(|_| HostError::NotFound)?;
            let note = state
                .notes
                .get(&name)
                .filter(|note| !setup_note(note))
                .ok_or(HostError::NotFound)?;
            let body = note.current.content.as_ref().ok_or(HostError::NotFound)?;
            let linked = linked(state, scope, binding, &name)?;
            let links = wire_links(note, key, scope)?;
            Ok(FullReply::Note {
                note: Box::new(full_row(note, &linked, worst(&links), writable)?),
                content: AssistantNoteContent {
                    title: body.title.clone(),
                    text: body.text.clone(),
                    tags: body.tags.clone(),
                    checklist: body
                        .checklist
                        .iter()
                        .map(|item| AssistantChecklistItem {
                            text: item.text.clone(),
                            done: item.done,
                        })
                        .collect(),
                },
                schedules: linked.own,
                links,
            })
        }
        FullAction::Relations { id } => related(state, id),
        FullAction::Preview { .. } | FullAction::Apply { .. } => Err(HostError::Revoked),
    }
}

fn note_change(change: &AssistantNotebook2Change) -> NoteChange {
    match &change.edit {
        Edit::Save { content } => {
            let content = NoteContent {
                title: content.title.clone(),
                text: content.text.clone(),
                tags: content.tags.clone(),
                checklist: content
                    .checklist
                    .iter()
                    .map(|item| ChecklistItem {
                        text: item.text.clone(),
                        done: item.done,
                    })
                    .collect(),
            };
            if change.expected == 0 {
                NoteChange::Create {
                    author: Author::Owner,
                    content,
                }
            } else {
                NoteChange::Replace { content }
            }
        }
        Edit::Check { index, done } => NoteChange::Check {
            index: usize::from(*index),
            done: *done,
        },
        Edit::Archive { archived } => NoteChange::Archive {
            archived: *archived,
        },
        Edit::Pin { pinned } => NoteChange::Pin { pinned: *pinned },
        Edit::Delete {} => NoteChange::Delete,
    }
}

enum Staged {
    /// The change is final without a review.
    Answer(FullReply),
    Ready {
        applied: AppliedNote,
        /// The rows before the change.
        linked: Vec<AssistantLinkedSchedule>,
        current: Option<u64>,
    },
}

fn stage_full(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    change: &AssistantNotebook2Change,
    now: Timestamp,
) -> Result<Staged, HostError> {
    let key = WorkId::try_from_str(&change.id).map_err(|_| HostError::NotFound)?;
    let previous = state.notes.get(&key);
    if change.id.starts_with("setup-") || previous.is_some_and(setup_note) {
        return Err(HostError::NotFound);
    }
    let current = previous.map(|note| note.current.revision);
    let deleted = previous.is_some_and(|note| note.current.content.is_none());
    let linked = linked(state, scope, binding, &key)?;
    let conflict = || {
        Staged::Answer(FullReply::Conflict {
            id: change.id.clone(),
            current_revision: current,
        })
    };
    let protected = || {
        Staged::Answer(FullReply::Protected {
            id: change.id.clone(),
        })
    };
    if previous.is_some_and(|note| {
        note.current.content.is_some()
            && note.current.revision == change.expected
            && (linked.locked || !matches!(note.current.author, Author::Owner))
    }) {
        return Ok(protected());
    }
    let choice = change.schedules.map(|choice| match choice {
        AssistantScheduleChoice::Cancel => LinkChoice::Cancel,
        AssistantScheduleChoice::Detach => LinkChoice::Detach,
    });
    // This path cannot stop a started job, trigger or publication. Only the
    // local operator holds those fences, so such a schedule may only be kept.
    let staged = stage_note(
        state,
        &key,
        change.expected,
        note_change(change),
        choice,
        now,
        &mut |row| {
            if busy(row) || &row.binding != binding {
                Err(HostError::Revoked)
            } else {
                Ok(())
            }
        },
    );
    Ok(match staged {
        Ok(StagedNote::Applied(applied)) => Staged::Ready {
            applied,
            linked: linked.own,
            current,
        },
        Ok(StagedNote::ChoiceRequired) => Staged::Answer(FullReply::ChoiceRequired {
            id: change.id.clone(),
            schedules: linked.own,
        }),
        Ok(StagedNote::Conflict) => conflict(),
        Err(StageError::Host(_)) => protected(),
        Err(StageError::Note(_)) if current.unwrap_or_default() != change.expected || deleted => {
            conflict()
        }
        Err(StageError::Note(_)) => {
            return Err(HostError::Denied("Notebook edit unavailable".into()));
        }
    })
}

/// Stage one change and either review it or accept its confirmation. The
/// second value ends the reply. Only a fresh `Applied` may be saved, after
/// everything else the staged state is dropped.
fn decide(
    state: &mut State,
    seal: &Seal<'_>,
    change: &AssistantNotebook2Change,
    confirmed: Option<(&str, Timestamp)>,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<(FullReply, Timestamp), HostError> {
    let (applied, linked, current) = match stage_full(state, seal.scope, seal.binding, change, now)?
    {
        Staged::Answer(reply) => return Ok((reply, expires_at)),
        Staged::Ready {
            applied,
            linked,
            current,
        } => (applied, linked, current),
    };
    let latest = now
        .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
        .map_err(|_| HostError::Revoked)?
        .min(expires_at);
    let refused = match confirmed {
        // A recorded change has nothing left to review.
        None => applied.note.replay,
        // A lost answer is repeated without its expired review.
        Some(_) if applied.note.replay => false,
        Some((review, until)) => {
            until <= now
                || until > latest
                || !bool::from(
                    review
                        .as_bytes()
                        .ct_eq(seal.review(change, &linked, until)?.as_bytes()),
                )
        }
    };
    if refused {
        return Ok((
            FullReply::Conflict {
                id: change.id.clone(),
                current_revision: current,
            },
            expires_at,
        ));
    }
    if confirmed.is_none() {
        return Ok((
            FullReply::Review {
                review: seal.review(change, &linked, latest)?,
                review_until: latest,
                schedules: linked,
            },
            latest,
        ));
    }
    Ok((
        FullReply::Applied {
            id: change.id.clone(),
            revision: applied.note.note.revision,
            current_revision: applied.note.current_revision,
            receipt: applied.receipt,
            replay: applied.note.replay,
            deleted: applied.note.deleted,
        },
        expires_at,
    ))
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
    use harw_protocol::uia::CoordinatorRef;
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

#[cfg(test)]
mod full_tests {
    use super::*;
    use harw_knowledge::workbench::assistant::{AssistantScope, Notebook};
    use harw_ops::workbench::agenda::{Agenda, Plan};
    use harw_types::DeviceId;
    use serde_json::json;
    use std::num::NonZeroU64;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    struct Fixture {
        state: State,
        scope: ContentDigest,
        binding: Binding,
        instance: AssistantInstanceRef,
        definition: DefinitionRef,
        now: Timestamp,
        expires_at: Timestamp,
    }

    fn content() -> AssistantNoteContent {
        AssistantNoteContent {
            title: Some("Trip".into()),
            text: "Buy the ticket".into(),
            tags: vec!["travel".into()],
            checklist: vec![AssistantChecklistItem {
                text: "passport".into(),
                done: false,
            }],
        }
    }

    fn change(
        expected: u64,
        edit: Edit,
        schedules: Option<AssistantScheduleChoice>,
    ) -> AssistantNotebook2Change {
        AssistantNotebook2Change {
            id: "trip".into(),
            expected,
            edit,
            schedules,
        }
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let scope = ContentDigest::of(b"instance");
            let now = Timestamp::now();
            Ok(Self {
                state: State {
                    notes: Notebook::new(AssistantScope::from_catalog_digest(scope)),
                    setup_proposal: None,
                    setup_steps: Vec::new(),
                    agenda: Agenda::default(),
                    enrolled: Vec::new(),
                    sharing: Vec::new(),
                    planning: Vec::new(),
                    scheduling: Vec::new(),
                    diagnosis: Default::default(),
                    watches: Vec::new(),
                },
                scope,
                binding: Binding {
                    device: DeviceId::try_from_str("owner")?,
                    enrollment: 1,
                    grant_revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"grant"),
                },
                instance: serde_json::from_value(json!({
                    "key":{"scope":{"issuer":"issuer","issuer_key_fingerprint":vec![1_u8; 32],
                        "tenant":"tenant","user_id":"user"},"instance_id":"assistant"},
                    "coordinator":{"node":"issuer","key_fingerprint":vec![1_u8; 32],"epoch":1}
                }))?,
                definition: serde_json::from_value(
                    json!({"id":"definition","revision":1,"digest":"ab".repeat(32)}),
                )?,
                now,
                expires_at: now.checked_add(SignedDuration::from_secs(3600))?,
            })
        }

        /// Answer on a copy and keep it only like the provider would save it.
        fn call(&mut self, action: FullAction) -> TestResult<FullReply> {
            let mut state: State = serde_json::from_value(serde_json::to_value(&self.state)?)?;
            let seal = Seal {
                key: &[7; 32],
                scope: self.scope,
                binding: &self.binding,
                instance: &self.instance,
                definition: &self.definition,
                config_revision: NonZeroU64::MIN,
                sharing_revision: NonZeroU64::MIN,
            };
            let result = match &action {
                FullAction::Preview { change } => {
                    decide(&mut state, &seal, change, None, self.now, self.expires_at)?.0
                }
                FullAction::Apply {
                    change,
                    review,
                    review_until,
                } => {
                    let confirmed = Some((review.as_str(), *review_until));
                    decide(
                        &mut state,
                        &seal,
                        change,
                        confirmed,
                        self.now,
                        self.expires_at,
                    )?
                    .0
                }
                read_only => read(&state, self.scope, &self.binding, true, &[7; 32], read_only)?,
            };
            let request = AssistantNotebook2Request {
                instance: self.instance.clone(),
                definition: self.definition.clone(),
                config_revision: NonZeroU64::MIN,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: Some(NonZeroU64::MIN),
                action,
            };
            let reply = AssistantNotebook2Reply {
                instance: self.instance.clone(),
                definition: self.definition.clone(),
                config_revision: NonZeroU64::MIN,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: NonZeroU64::MIN,
                checked_at: self.now,
                expires_at: self.expires_at,
                writable: true,
                result,
            };
            reply.validate_for(&request).map_err(|_| "wire contract")?;
            if matches!(reply.result, FullReply::Applied { replay: false, .. }) {
                self.state = state;
            }
            Ok(reply.result)
        }

        fn preview(
            &mut self,
            change: &AssistantNotebook2Change,
        ) -> TestResult<(String, Timestamp)> {
            match self.call(FullAction::Preview {
                change: change.clone(),
            })? {
                FullReply::Review {
                    review,
                    review_until,
                    ..
                } => Ok((review, review_until)),
                _ => Err("no review".into()),
            }
        }

        fn apply(&mut self, change: &AssistantNotebook2Change) -> TestResult<FullReply> {
            let (review, review_until) = self.preview(change)?;
            self.call(FullAction::Apply {
                change: change.clone(),
                review,
                review_until,
            })
        }

        fn created() -> TestResult<Self> {
            let mut fixture = Self::new()?;
            let create = change(0, Edit::Save { content: content() }, None);
            assert!(matches!(
                fixture.apply(&create)?,
                FullReply::Applied { revision: 1, .. }
            ));
            Ok(fixture)
        }

        fn remind(&mut self, id: &str, binding: Binding) -> TestResult {
            let source = self
                .state
                .notes
                .get(&WorkId::try_from_str("trip")?)
                .and_then(Note::source)
                .ok_or("source")?;
            let plan = Plan {
                id: WorkId::try_from_str(id)?,
                source,
                action: Action::Reminder,
                due_at: self.now.checked_add(SignedDuration::from_secs(600))?,
                timezone: "UTC".into(),
                expires_at: self.expires_at,
                recurrence: None,
                quiet_hours: None,
            };
            let approval = standing_approval(self.scope, &binding, &plan)?;
            self.state.agenda.register(
                plan,
                &self.state.notes,
                binding,
                approval,
                self.now,
                self.expires_at,
            )?;
            Ok(())
        }

        fn status(&self, id: &str) -> TestResult<Status> {
            let id = WorkId::try_from_str(id)?;
            Ok(self.state.agenda.find(&id).ok_or("schedule")?.status)
        }
    }

    fn get() -> FullAction {
        FullAction::Get { id: "trip".into() }
    }

    #[test]
    fn structured_notes_round_trip_and_stay_editable_after_archiving() -> TestResult {
        let mut fixture = Fixture::created()?;
        let steps = [
            Edit::Check {
                index: 0,
                done: true,
            },
            Edit::Pin { pinned: true },
            Edit::Archive { archived: true },
        ];
        for (edit, expected) in steps.into_iter().zip(1..) {
            assert!(matches!(
                fixture.apply(&change(expected, edit, None))?,
                FullReply::Applied { replay: false, .. }
            ));
        }
        let FullReply::Note { note, content, .. } = fixture.call(get())? else {
            return Err("no note".into());
        };
        assert!(note.editable && note.archived && note.pinned);
        assert_eq!((note.checklist_done, note.checklist_total), (1, 1));
        assert_eq!(content.title.as_deref(), Some("Trip"));
        let list = |archived| FullAction::List {
            query: String::new(),
            archived,
            offset: 0,
        };
        assert!(
            matches!(fixture.call(list(false))?, FullReply::Notes { rows, .. } if rows.is_empty())
        );
        assert!(
            matches!(fixture.call(list(true))?, FullReply::Notes { rows, .. } if rows.len() == 1)
        );
        Ok(())
    }

    #[test]
    fn a_linked_schedule_needs_a_choice_that_yields_one_repeatable_receipt() -> TestResult {
        use AssistantScheduleChoice::{Cancel, Detach};
        for (choice, other, status) in [
            (Cancel, Detach, Status::SourceChanged),
            (Detach, Cancel, Status::Scheduled),
        ] {
            let mut fixture = Fixture::created()?;
            let binding = fixture.binding.clone();
            fixture.remind("one", binding)?;
            let open = change(1, Edit::Delete {}, None);
            assert!(matches!(
                fixture.call(FullAction::Preview { change: open })?,
                FullReply::ChoiceRequired { schedules, .. }
                    if schedules.len() == 1 && schedules[0].id == "one"
            ));
            assert_eq!(fixture.status("one")?, Status::Scheduled);
            let chosen = change(1, Edit::Delete {}, Some(choice));
            let (review, review_until) = fixture.preview(&chosen)?;
            // A preview never changes the notebook.
            assert!(matches!(fixture.call(get())?, FullReply::Note { .. }));
            let apply = |change: AssistantNotebook2Change| FullAction::Apply {
                change,
                review: review.clone(),
                review_until,
            };
            let FullReply::Applied {
                receipt,
                replay: false,
                deleted: true,
                ..
            } = fixture.call(apply(chosen.clone()))?
            else {
                return Err("not applied".into());
            };
            assert_eq!(fixture.status("one")?, status);
            assert!(matches!(
                fixture.call(apply(chosen))?,
                FullReply::Applied { receipt: stored, replay: true, .. } if stored == receipt
            ));
            assert!(matches!(
                fixture.call(apply(change(1, Edit::Delete {}, Some(other))))?,
                FullReply::Conflict {
                    current_revision: Some(2),
                    ..
                }
            ));
        }
        Ok(())
    }

    #[test]
    fn a_review_covers_the_exact_change_schedules_and_time() -> TestResult {
        let mut fixture = Fixture::created()?;
        let pin = change(1, Edit::Pin { pinned: true }, None);
        let (review, review_until) = fixture.preview(&pin)?;
        let archive = change(1, Edit::Archive { archived: true }, None);
        let conflict = |reply: FullReply| matches!(reply, FullReply::Conflict { .. });
        assert!(conflict(fixture.call(FullAction::Apply {
            change: archive,
            review: review.clone(),
            review_until,
        })?));
        // The chosen window is part of the review.
        assert!(conflict(fixture.call(FullAction::Apply {
            change: pin.clone(),
            review: review.clone(),
            review_until: review_until.checked_sub(SignedDuration::from_secs(1))?,
        })?));
        let kept = change(
            1,
            Edit::Pin { pinned: true },
            Some(AssistantScheduleChoice::Detach),
        );
        let (review, review_until) = fixture.preview(&kept)?;
        let binding = fixture.binding.clone();
        fixture.remind("later", binding)?;
        assert!(conflict(fixture.call(FullAction::Apply {
            change: kept,
            review,
            review_until,
        })?));
        assert_eq!(fixture.status("later")?, Status::Scheduled);
        Ok(())
    }

    #[test]
    fn foreign_schedules_lock_the_note_without_being_disclosed() -> TestResult {
        let mut fixture = Fixture::created()?;
        let foreign = Binding {
            enrollment: 2,
            ..fixture.binding.clone()
        };
        fixture.remind("private", foreign)?;
        assert!(matches!(
            fixture.call(get())?,
            FullReply::Note { note, schedules, .. }
                if !note.editable && note.schedules == 0 && schedules.is_empty()
        ));
        for choice in [
            None,
            Some(AssistantScheduleChoice::Cancel),
            Some(AssistantScheduleChoice::Detach),
        ] {
            assert!(matches!(
                fixture.call(FullAction::Preview {
                    change: change(1, Edit::Pin { pinned: true }, choice)
                })?,
                FullReply::Protected { .. }
            ));
        }
        assert_eq!(fixture.status("private")?, Status::Scheduled);
        Ok(())
    }

    #[test]
    fn a_started_schedule_can_only_be_kept_from_here() -> TestResult {
        let mut fixture = Fixture::created()?;
        let binding = fixture.binding.clone();
        fixture.remind("one", binding.clone())?;
        let id = WorkId::try_from_str("one")?;
        let due = fixture.now.checked_add(SignedDuration::from_secs(600))?;
        fixture
            .state
            .agenda
            .reserve(&id, &binding, &fixture.state.notes, due)?
            .ok_or("reservation")?;
        let edit = || Edit::Pin { pinned: true };
        assert!(matches!(
            fixture.call(FullAction::Preview {
                change: change(1, edit(), Some(AssistantScheduleChoice::Cancel))
            })?,
            FullReply::Protected { .. }
        ));
        assert!(matches!(
            fixture.apply(&change(1, edit(), Some(AssistantScheduleChoice::Detach)))?,
            FullReply::Applied { .. }
        ));
        let row = fixture.state.agenda.find(&id).ok_or("schedule")?;
        assert!(row.reservation.is_some() && row.detached.is_some());
        Ok(())
    }

    fn link(target: LinkTarget, revision: u64, pin: Option<ContentDigest>) -> NoteChange {
        NoteChange::Link {
            target,
            basis: false,
            revision,
            pin,
        }
    }

    #[test]
    fn links_travel_as_kind_and_state_without_any_name() -> TestResult {
        use harw_knowledge::workbench::assistant::link::Standing;
        let mut fixture = Fixture::created()?;
        let key = WorkId::try_from_str("trip")?;
        let project = ContentDigest::of(b"project");
        let fact = LinkTarget::Memory {
            space: "privatespace".into(),
            fact: "privatefact".into(),
        };
        let gone = LinkTarget::Memory {
            space: "privatespace".into(),
            fact: "forgotten".into(),
        };
        let task = LinkTarget::Task {
            project,
            plan: "privateplan".into(),
            id: "privatetask".into(),
        };
        let run = LinkTarget::Evidence {
            schedule: WorkId::try_from_str("privatewatch")?,
            run: WorkId::try_from_str("work:1")?,
        };
        let pin = Some(ContentDigest::of(b"text"));
        let changes = [
            link(fact, 1, None),
            link(gone, 1, None),
            link(task, 4, pin),
            link(run, 1, None),
        ];
        for (change, expected) in changes.into_iter().zip(1..) {
            fixture
                .state
                .notes
                .apply(&key, expected, change, fixture.now)?;
        }
        fixture.state.notes.settle_links(|link| match &link.target {
            Some(LinkTarget::Memory { fact, .. }) if fact == "forgotten" => Standing::Gone,
            Some(LinkTarget::Memory { .. }) => Standing::Live(2),
            Some(LinkTarget::Evidence { .. }) => Standing::Live(1),
            _ => Standing::Unknown,
        });
        let before = serde_json::to_vec(&fixture.state)?;
        // `call` also checks the answer like a remote device does.
        let reply = fixture.call(get())?;
        let text = serde_json::to_string(&reply)?;
        for name in ["private", "forgotten", "work:1", &project.to_string()] {
            assert!(!text.contains(name), "{name}");
        }
        let FullReply::Note { note, links, .. } = reply else {
            return Err("no note".into());
        };
        let states: Vec<_> = links
            .iter()
            .map(|row| (row.state, row.revision, row.current_revision))
            .collect();
        assert_eq!(
            states,
            [
                (AssistantNoteLinkState::NeedsReview, Some(1), Some(2)),
                (AssistantNoteLinkState::Withdrawn, None, None),
                (AssistantNoteLinkState::Current, Some(4), None),
                (AssistantNoteLinkState::Current, None, Some(1)),
            ]
        );
        assert_eq!(note.link_state, Some(AssistantNoteLinkState::Withdrawn));
        assert_eq!(serde_json::to_vec(&fixture.state)?, before);
        Ok(())
    }

    #[test]
    fn references_name_notes_and_topics_but_never_a_setup_receipt() -> TestResult {
        let mut fixture = Fixture::created()?;
        let receipt = ContentDigest::of(b"bootstrap");
        let setup = WorkId::try_from_str(&format!("setup-{receipt}"))?;
        fixture.state.notes.apply(
            &setup,
            0,
            NoteChange::Create {
                author: Author::Setup { receipt },
                content: super::super::setup_content(receipt),
            },
            fixture.now,
        )?;
        let (trip, hotel) = (
            WorkId::try_from_str("trip")?,
            WorkId::try_from_str("hotel")?,
        );
        let mut create = change(0, Edit::Save { content: content() }, None);
        create.id = "hotel".into();
        fixture.apply(&create)?;
        let to = |id: &WorkId| link(LinkTarget::Note { id: id.clone() }, 1, None);
        for (from, expected, target) in [
            (&trip, 1, &hotel),
            (&trip, 2, &setup),
            (&hotel, 1, &trip),
            (&setup, 1, &trip),
        ] {
            fixture
                .state
                .notes
                .apply(from, expected, to(target), fixture.now)?;
        }
        let read = |id: &str| FullAction::Relations { id: id.into() };
        let FullReply::Relations {
            rows,
            removed: 0,
            more: false,
            ..
        } = fixture.call(read("trip"))?
        else {
            return Err("no references".into());
        };
        let seen: Vec<_> = rows
            .iter()
            .map(|row| (row.id.as_str(), row.incoming))
            .collect();
        assert_eq!(seen, [("hotel", false), ("hotel", true)]);
        assert!(fixture.call(read(setup.as_str())).is_err());
        // A note link is not one of the typed links of the note itself.
        let FullReply::Note { note, links, .. } = fixture.call(get())? else {
            return Err("no note".into());
        };
        assert!(links.is_empty() && note.link_state.is_none());
        Ok(())
    }

    #[test]
    fn setup_notes_do_not_exist_here() -> TestResult {
        let mut fixture = Fixture::new()?;
        let receipt = ContentDigest::of(b"bootstrap");
        let id = format!("setup-{receipt}");
        fixture.state.notes.apply(
            &WorkId::try_from_str(&id)?,
            0,
            NoteChange::Create {
                author: Author::Setup { receipt },
                content: super::super::setup_content(receipt),
            },
            fixture.now,
        )?;
        assert!(fixture.call(FullAction::Get { id: id.clone() }).is_err());
        let mut edit = change(1, Edit::Pin { pinned: true }, None);
        edit.id = id;
        assert!(fixture.call(FullAction::Preview { change: edit }).is_err());
        Ok(())
    }
}
