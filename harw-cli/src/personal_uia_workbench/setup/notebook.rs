//! Explicit remote sharing is independent of the minimal setup projection.
//! A notebook grant cannot create, resume or widen a schedule and grants no
//! access. A link names only what this device may already see. A note becomes
//! a fact or a task only with the separate memory or planning release of the
//! same device, and through the same functions as the local command.
//!
//! The first notebook version edits plain owner notes only, and never while a
//! schedule depends on the current revision. The second one edits complete
//! owner notes. It stops or keeps linked schedules of the same enrollment in
//! the same encrypted commit, but only after an explicit choice, and it never
//! touches a job, trigger or publication.

use std::{collections::HashMap, fs::File, path::Path, sync::Arc};

use harw_knowledge::workbench::{
    assistant::{
        Author, ChecklistItem, Note, NoteChange, NoteContent, NoteRef,
        link::{
            Kind as LinkKind, Link, LinkEdit, Source as LinkSource, State as LinkState,
            Target as LinkTarget,
        },
    },
    topic::TopicRefusal,
};
use harw_ops::workbench::agenda::{
    Action, Binding, Delta, Entry, LinkChoice, MemoryPick, Notification, Question, Status,
};
use harw_protocol::uia::{
    ASSISTANT_DOMAIN_REVIEW_SECS, ASSISTANT_NOTE_RELATIONS, ASSISTANT_NOTE_SCHEDULES,
    ASSISTANT_NOTEBOOK2_PAGE, ASSISTANT_WORKBENCH_PAGE as PAGE, AssistantAutomationKind,
    AssistantAutomationStatus, AssistantChecklistItem, AssistantInstanceRef,
    AssistantLinkedSchedule, AssistantNoteAuthor, AssistantNoteContent, AssistantNoteLink,
    AssistantNoteLinkKind, AssistantNoteLinkRef, AssistantNoteLinkState, AssistantNoteRelation,
    AssistantNoteRelationKind, AssistantNoteRow, AssistantNoteTarget,
    AssistantNotebook2Action as FullAction, AssistantNotebook2Change,
    AssistantNotebook2Edit as Edit, AssistantNotebook2Reply, AssistantNotebook2Request,
    AssistantNotebook2Result as FullReply, AssistantNotebook2Row, AssistantScheduleChoice,
    AssistantScheduleKind as Kind, AssistantScheduleRow, AssistantScheduleStatus as StateLabel,
    AssistantWorkbenchAction as Request, AssistantWorkbenchRequest,
    AssistantWorkbenchResult as Reply, DefinitionRef,
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebook2Provider, AssistantNotebookWitness,
    AssistantWorkbenchProjection, AssistantWorkbenchProvider, HostError, SessionHost,
    membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::super::{
    RejectedChange,
    commands::{Becomes, Converted, Desk, Origin, StageError, StagedNote, stage_note},
    links::{self, Sight},
    planning,
};
use super::{Fleet, Opened, Snapshot, Source, State, Witness, digest, standing_approval};
use crate::personal_uia_memory::{fact_shown, promote_note_for};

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
        next_due: entry.regular_due(),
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
        let device = Device {
            source: self,
            sight: Sight {
                home: &self.home,
                remote: &self.remote,
                directory: &self.directory,
                profile: &self.profile,
                record,
                member,
                binding: &binding,
                epoch: self.instance.coordinator.epoch,
            },
            scope,
            expires_at,
            attached,
        };
        let Decision {
            reply: result,
            until,
            effect,
        } = match &request.action {
            FullAction::List { .. } | FullAction::Get { .. } | FullAction::Relations { .. } => {
                // For this answer only. A read never saves the notebook.
                links::look(&device.sight, &mut session.state);
                let state = &session.state;
                Decision::plain(
                    read(state, scope, &binding, writable, key, &request.action)?,
                    expires_at,
                )
            }
            FullAction::Preview { change } => decide(
                &mut session.state,
                &seal,
                &device,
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
                &device,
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
            let live = || {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            };
            if let Some(effect) = &effect {
                if !live() || Timestamp::now() >= *review_until {
                    return Err(HostError::Revoked);
                }
                effect.run(&device, &session.state, &binding)?;
            }
            // Without the link the change is not applied. The same request
            // then finds the fact or task and only adds the link.
            session
                .save_guarded(*review_until, None, live)
                .map_err(|error| {
                    effect
                        .as_ref()
                        .map_or(error, |effect| effect.becomes.unfinished())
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

/// What only the asking device can answer outside the notebook.
trait Reach: Desk {
    /// Revision and pin of a target that this device sees now.
    fn current(&self, state: &State, target: &LinkTarget) -> Option<(u64, Option<ContentDigest>)>;

    /// Whether the target was removed for good.
    fn gone(&self, state: &State, target: &LinkTarget) -> bool;

    /// Whether the memory release of this device shows this fact.
    fn shows(&self, space: &str, fact: &str) -> bool;

    /// The goal or task behind a handle of the released planning view.
    fn planned(&self, state: &State, goal: bool, handle: &str) -> Option<LinkTarget>;
}

/// The rights of one admitted device. Every call checks them again.
struct Device<'a> {
    source: &'a Source,
    sight: Sight<'a>,
    scope: ContentDigest,
    expires_at: Timestamp,
    attached: &'a dyn Fn() -> bool,
}

impl Desk for Device<'_> {
    fn scope(&self) -> ContentDigest {
        self.scope
    }

    fn remember(
        &self,
        pick: &MemoryPick,
        text: &str,
        mutation: &str,
        confirm: Option<&str>,
    ) -> Result<Value, HostError> {
        promote_note_for(
            self.source,
            self.sight.record,
            self.sight.member,
            (self.sight.binding.grant_revision, self.expires_at),
            (pick.space.as_str(), pick.fact.as_str()),
            text,
            mutation,
            confirm,
            self.attached,
        )
    }

    fn task(
        &self,
        grant: &planning::Grant,
        note: &NoteRef,
        objective: &str,
        confirm: bool,
    ) -> Result<Converted, HostError> {
        let live = || {
            self.source.current().is_ok() && (self.attached)() && Timestamp::now() < self.expires_at
        };
        let added = grant.add_task_for(&self.sight, self.scope, note, objective, confirm, &live)?;
        Ok(Converted {
            target: added.target,
            revision: added.revision,
            pin: Some(added.pin),
            existing: added.existing,
            review: added.review.to_string(),
        })
    }
}

impl Reach for Device<'_> {
    fn current(&self, state: &State, target: &LinkTarget) -> Option<(u64, Option<ContentDigest>)> {
        links::current(&self.sight, state, target).ok()
    }

    fn gone(&self, state: &State, target: &LinkTarget) -> bool {
        links::gone(&self.sight, state, target)
    }

    fn shows(&self, space: &str, fact: &str) -> bool {
        fact_shown(
            self.source,
            self.sight.record,
            self.sight.member,
            (self.sight.binding.grant_revision, self.expires_at),
            (space, fact),
        )
        .unwrap_or(false)
    }

    fn planned(&self, state: &State, goal: bool, handle: &str) -> Option<LinkTarget> {
        state
            .planning
            .iter()
            .find(|grant| &grant.binding == self.sight.binding)?
            .named(&self.sight, self.scope, goal, handle)
            .ok()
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
    /// `pins` names the target of a new link. The other changes have none and
    /// keep their exact review bytes.
    fn review(
        &self,
        change: &AssistantNotebook2Change,
        linked: &[AssistantLinkedSchedule],
        pins: Option<ContentDigest>,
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
        let reviewed = match pins {
            None => reviewed,
            Some(pins) => Zeroizing::new(
                serde_json::to_vec(&(
                    "harw.personal-uia.notebook2.link-review/v1",
                    ContentDigest::of(&reviewed),
                    pins,
                ))
                .map_err(|_| HostError::Revoked)?,
            ),
        };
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
    entry.run_requested()
        || entry.reservation.is_some()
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
            next_due: entry.regular_due(),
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

fn wire_kind(kind: LinkKind) -> Option<AssistantNoteLinkKind> {
    Some(match kind {
        LinkKind::Note => return None,
        LinkKind::Memory => AssistantNoteLinkKind::Memory,
        LinkKind::Job => AssistantNoteLinkKind::Job,
        LinkKind::Goal => AssistantNoteLinkKind::Goal,
        LinkKind::Task => AssistantNoteLinkKind::Task,
        LinkKind::Evidence => AssistantNoteLinkKind::Evidence,
    })
}

fn wire_target(
    target: &LinkTarget,
    key: &[u8; 32],
    scope: ContentDigest,
) -> Result<String, HostError> {
    let named = serde_json::to_vec(&("harw.personal-uia.notebook2.link/v1", scope, target))
        .map(Zeroizing::new)
        .map_err(|_| HostError::Revoked)?;
    let hash = blake3::keyed_hash(key, &named).to_hex();
    Ok(hash.chars().take(16).collect())
}

/// The links of a note without any name. The target is an opaque value that
/// ends with this process, so it only tells two links apart and names the one
/// to remove. Links to other notes are answered by `related`.
fn wire_links(
    note: &Note,
    key: &[u8; 32],
    scope: ContentDigest,
) -> Result<Vec<AssistantNoteLink>, HostError> {
    let mut rows = Vec::new();
    for link in &note.links {
        let Some(kind) = wire_kind(link.kind) else {
            continue;
        };
        let target = link
            .target
            .as_ref()
            .map(|target| wire_target(target, key, scope))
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

/// None for a link or a conversion, which `wanted` resolves.
fn note_change(change: &AssistantNotebook2Change) -> Option<NoteChange> {
    Some(match &change.edit {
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
        Edit::Link { .. } | Edit::Unlink { .. } | Edit::Remember { .. } | Edit::Task { .. } => {
            return None;
        }
    })
}

/// The entry that a link names. A handle or a schedule of another device
/// yields none, like a missing one.
fn named(
    state: &State,
    binding: &Binding,
    reach: &dyn Reach,
    target: &AssistantNoteTarget,
) -> Option<LinkTarget> {
    let work = |id: &str| WorkId::try_from_str(id).ok();
    match target {
        AssistantNoteTarget::Note { id } => {
            let id = work(id)?;
            let hidden =
                id.as_str().starts_with("setup-") || state.notes.get(&id).is_some_and(setup_note);
            (!hidden).then_some(LinkTarget::Note { id })
        }
        AssistantNoteTarget::Memory { space, fact } => Some(LinkTarget::Memory {
            space: space.clone(),
            fact: fact.clone(),
        }),
        AssistantNoteTarget::Goal { id } => reach.planned(state, true, id),
        AssistantNoteTarget::Task { id } => reach.planned(state, false, id),
        AssistantNoteTarget::Evidence { schedule, run } => {
            let schedule = work(schedule)?;
            state
                .agenda
                .find(&schedule)
                .is_some_and(|entry| &entry.binding == binding)
                .then(|| LinkTarget::Evidence {
                    schedule,
                    run: run.clone(),
                })
        }
    }
}

/// Digest of the exact target that a review covers.
fn pins(
    target: &LinkTarget,
    revision: u64,
    pin: Option<ContentDigest>,
) -> Result<ContentDigest, RejectedChange> {
    digest(&(
        "harw.personal-uia.notebook2.target/v1",
        target,
        revision,
        pin,
    ))
    .map_err(|_| RejectedChange::Protected)
}

/// A target with the revision and the pin of a new link. A target that this
/// device does not see has revision zero. The notebook then only answers a
/// repeated change, so a missing, a hidden and a withdrawn one look the same.
type Aim = (LinkTarget, u64, Option<ContentDigest>);

fn aim(
    state: &State,
    binding: &Binding,
    reach: &dyn Reach,
    target: &AssistantNoteTarget,
) -> Result<Aim, RejectedChange> {
    let target = named(state, binding, reach, target).ok_or(RejectedChange::Protected)?;
    let shown = match &target {
        LinkTarget::Memory { space, fact } => reach.shows(space, fact),
        _ => true,
    };
    let (revision, pin) = shown
        .then(|| reach.current(state, &target))
        .flatten()
        .unwrap_or((0, None));
    Ok((target, revision, pin))
}

/// Place of the one link to remove and the name of the request. Removing it
/// needs no right on its target. Only a target that is spelled out must be
/// visible, because the answer would otherwise confirm a guessed name.
fn unlinked(
    state: &State,
    seal: &Seal<'_>,
    reach: &dyn Reach,
    links: &[Link],
    exact: bool,
    wanted: &AssistantNoteLinkRef,
) -> Result<(Option<usize>, ContentDigest), RejectedChange> {
    let request = digest(&("harw.personal-uia.notebook2.unlink/v1", wanted))
        .map_err(|_| RejectedChange::Protected)?;
    // Another revision can only belong to a repeated change.
    if !exact {
        return Ok((None, request));
    }
    let mut found = Vec::new();
    match wanted {
        AssistantNoteLinkRef::Target { target } => {
            let target = named(state, seal.binding, reach, target).filter(|target| match target {
                LinkTarget::Memory { space, fact } => reach.shows(space, fact),
                _ => true,
            });
            if let Some(target) = target {
                found.extend(
                    links
                        .iter()
                        .position(|link| link.target.as_ref() == Some(&target)),
                );
            }
        }
        AssistantNoteLinkRef::Row { link: kind, target } => {
            for (index, link) in links.iter().enumerate() {
                if wire_kind(link.kind) == Some(*kind)
                    && let Some(stored) = &link.target
                    && wire_target(stored, seal.key, seal.scope)
                        .is_ok_and(|handle| &handle == target)
                {
                    found.push(index);
                }
            }
        }
        AssistantNoteLinkRef::Withdrawn { link: kind } => {
            for (index, link) in links.iter().enumerate() {
                if wire_kind(link.kind) == *kind
                    && link
                        .target
                        .as_ref()
                        .is_none_or(|target| reach.gone(state, target))
                {
                    found.push(index);
                }
            }
            // Nothing tells several of them apart.
            if found.len() != 1 {
                return Err(RejectedChange::Conflict);
            }
        }
    }
    Ok((found.first().copied(), request))
}

/// A fact or task that was reviewed but does not exist yet.
struct Effect {
    becomes: Becomes,
    origin: Origin,
    planned: Converted,
}

impl Effect {
    /// Create it once, as the last step before its link is saved.
    fn run(&self, desk: &dyn Desk, state: &State, binding: &Binding) -> Result<(), HostError> {
        let planned = &self.planned;
        let review = Some(planned.review.as_str());
        let created = self
            .becomes
            .run(desk, state, binding, &self.origin, review)?;
        if created.target != planned.target
            || created.revision != planned.revision
            || created.pin != planned.pin
        {
            return Err(self.becomes.unfinished());
        }
        Ok(())
    }
}

/// One change of a note in the words of the notebook.
struct Wanted {
    change: NoteChange,
    pins: Option<ContentDigest>,
    effect: Option<Box<Effect>>,
}

/// Resolve everything that a change needs outside of its note. This changes
/// nothing, neither in the notebook nor elsewhere.
fn wanted(
    state: &State,
    seal: &Seal<'_>,
    reach: &dyn Reach,
    change: &AssistantNotebook2Change,
    note: Option<&Note>,
) -> Result<Wanted, RejectedChange> {
    if let Some(change) = note_change(change) {
        return Ok(Wanted {
            change,
            pins: None,
            effect: None,
        });
    }
    let exact = note.is_some_and(|note| note.current.revision == change.expected);
    let becomes = match &change.edit {
        Edit::Link { target, source, .. } => {
            let (target, revision, pin) = aim(state, seal.binding, reach, target)?;
            return Ok(Wanted {
                pins: Some(pins(&target, revision, pin)?),
                change: NoteChange::Link {
                    target,
                    basis: *source,
                    revision,
                    pin,
                },
                effect: None,
            });
        }
        Edit::Unlink { link, .. } => {
            let links = note.map_or(&[][..], |note| note.links.as_slice());
            let (index, named) = unlinked(state, seal, reach, links, exact, link)?;
            return Ok(Wanted {
                change: NoteChange::UnlinkNamed { index, named },
                pins: None,
                effect: None,
            });
        }
        Edit::Remember { space, fact } => Becomes::Fact(MemoryPick {
            space: space.clone(),
            fact: fact.clone(),
        }),
        Edit::Task { objective } => Becomes::Task(objective.clone()),
        _ => return Err(RejectedChange::Protected),
    };
    // The answer never tells why the memory or the plan refused.
    let refused = || {
        if exact {
            RejectedChange::Protected
        } else {
            RejectedChange::Conflict
        }
    };
    let origin = Origin::at(state, &change.id, change.expected).map_err(|_| refused())?;
    let planned = becomes
        .run(reach, state, seal.binding, &origin, None)
        .map_err(|_| refused())?;
    if !origin.latest && !planned.existing {
        return Err(RejectedChange::Conflict);
    }
    // An earlier call created the entry and only its link is missing.
    if planned.existing && exact && reach.current(state, &planned.target).is_none() {
        return Err(RejectedChange::Protected);
    }
    Ok(Wanted {
        change: NoteChange::Link {
            target: planned.target.clone(),
            basis: false,
            revision: planned.revision,
            pin: planned.pin,
        },
        pins: Some(pins(&planned.target, planned.revision, planned.pin)?),
        effect: (!planned.existing).then(|| {
            Box::new(Effect {
                becomes,
                origin,
                planned,
            })
        }),
    })
}

/// The stored change as the answer names it.
struct Settled {
    revision: u64,
    current_revision: u64,
    receipt: ContentDigest,
    replay: bool,
    deleted: bool,
}

enum Staged {
    /// The change is final without a review.
    Answer(FullReply),
    Ready {
        settled: Settled,
        /// The rows before the change.
        linked: Vec<AssistantLinkedSchedule>,
        current: Option<u64>,
        pins: Option<ContentDigest>,
        effect: Option<Box<Effect>>,
    },
}

fn answer(refusal: RejectedChange, id: &str, current: Option<u64>) -> Staged {
    Staged::Answer(match refusal {
        RejectedChange::Conflict => FullReply::Conflict {
            id: id.to_owned(),
            current_revision: current,
        },
        RejectedChange::Protected => FullReply::Protected { id: id.to_owned() },
    })
}

/// Change the links of a research topic. No schedule uses it as its source.
fn stage_topic(
    state: &mut State,
    seal: &Seal<'_>,
    reach: &dyn Reach,
    change: &AssistantNotebook2Change,
    now: Timestamp,
) -> Result<Staged, HostError> {
    let key = WorkId::try_from_str(&change.id).map_err(|_| HostError::NotFound)?;
    let topic = state.notes.topics().get(&key);
    let current = topic.map(|topic| topic.revision);
    let edit = match &change.edit {
        Edit::Link { target, .. } => {
            aim(state, seal.binding, reach, target).and_then(|(target, revision, pin)| {
                let pins = pins(&target, revision, pin)?;
                let edit = LinkEdit::Set {
                    target,
                    revision,
                    pin,
                };
                Ok((edit, Some(pins)))
            })
        }
        Edit::Unlink { link, .. } => {
            let links = topic.map_or(&[][..], |topic| topic.links.as_slice());
            let exact = current == Some(change.expected);
            unlinked(state, seal, reach, links, exact, link)
                .map(|(index, named)| (LinkEdit::RemoveNamed { index, named }, None))
        }
        _ => Err(RejectedChange::Protected),
    };
    let (edit, pins) = match edit {
        Ok(edit) => edit,
        Err(refusal) => return Ok(answer(refusal, &change.id, current)),
    };
    Ok(
        match state.notes.link_topic(&key, change.expected, edit, now) {
            Ok(receipt) => Staged::Ready {
                settled: Settled {
                    revision: receipt.revision,
                    current_revision: receipt.current_revision,
                    receipt: receipt.receipt,
                    replay: receipt.replay,
                    deleted: false,
                },
                linked: Vec::new(),
                current,
                pins,
                effect: None,
            },
            Err(TopicRefusal::Conflict { current }) => {
                answer(RejectedChange::Conflict, &change.id, current)
            }
            Err(TopicRefusal::Refused(_)) => answer(RejectedChange::Protected, &change.id, current),
        },
    )
}

fn stage_full(
    state: &mut State,
    seal: &Seal<'_>,
    reach: &dyn Reach,
    change: &AssistantNotebook2Change,
    now: Timestamp,
) -> Result<Staged, HostError> {
    if matches!(
        change.edit,
        Edit::Link { topic: true, .. } | Edit::Unlink { topic: true, .. }
    ) {
        return stage_topic(state, seal, reach, change, now);
    }
    let binding = seal.binding;
    let key = WorkId::try_from_str(&change.id).map_err(|_| HostError::NotFound)?;
    let previous = state.notes.get(&key);
    if change.id.starts_with("setup-") || previous.is_some_and(setup_note) {
        return Err(HostError::NotFound);
    }
    let current = previous.map(|note| note.current.revision);
    let deleted = previous.is_some_and(|note| note.current.content.is_none());
    let linked = linked(state, seal.scope, binding, &key)?;
    let conflict = || answer(RejectedChange::Conflict, &change.id, current);
    let protected = || answer(RejectedChange::Protected, &change.id, current);
    if previous.is_some_and(|note| {
        note.current.content.is_some()
            && note.current.revision == change.expected
            && (linked.locked || !matches!(note.current.author, Author::Owner))
    }) {
        return Ok(protected());
    }
    let plain = note_change(change).is_some();
    let Wanted {
        change: edit,
        pins,
        effect,
    } = match wanted(state, seal, reach, change, previous) {
        Ok(wanted) => wanted,
        Err(refusal) => return Ok(answer(refusal, &change.id, current)),
    };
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
        edit,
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
            settled: Settled {
                revision: applied.note.note.revision,
                current_revision: applied.note.current_revision,
                receipt: applied.receipt,
                replay: applied.note.replay,
                deleted: applied.note.deleted,
            },
            linked: linked.own,
            current,
            pins,
            effect,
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
        // The target is missing or hidden, or the note takes no more links.
        Err(StageError::Note(_)) if !plain => protected(),
        Err(StageError::Note(_)) => {
            return Err(HostError::Denied("Notebook edit unavailable".into()));
        }
    })
}

struct Decision {
    reply: FullReply,
    /// End of the reply.
    until: Timestamp,
    /// Only with a fresh `Applied`. It must run before the state is saved.
    effect: Option<Box<Effect>>,
}

impl Decision {
    fn plain(reply: FullReply, until: Timestamp) -> Self {
        Self {
            reply,
            until,
            effect: None,
        }
    }
}

/// Stage one change and either review it or accept its confirmation. Only a
/// fresh `Applied` may be saved, after everything else the staged state is
/// dropped.
fn decide(
    state: &mut State,
    seal: &Seal<'_>,
    reach: &dyn Reach,
    change: &AssistantNotebook2Change,
    confirmed: Option<(&str, Timestamp)>,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<Decision, HostError> {
    let (settled, linked, current, pins, effect) =
        match stage_full(state, seal, reach, change, now)? {
            Staged::Answer(reply) => return Ok(Decision::plain(reply, expires_at)),
            Staged::Ready {
                settled,
                linked,
                current,
                pins,
                effect,
            } => (settled, linked, current, pins, effect),
        };
    let latest = now
        .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
        .map_err(|_| HostError::Revoked)?
        .min(expires_at);
    let refused = match confirmed {
        // A recorded change has nothing left to review.
        None => settled.replay,
        // A lost answer is repeated without its expired review.
        Some(_) if settled.replay => false,
        Some((review, until)) => {
            until <= now
                || until > latest
                || !bool::from(
                    review
                        .as_bytes()
                        .ct_eq(seal.review(change, &linked, pins, until)?.as_bytes()),
                )
        }
    };
    if refused {
        return Ok(Decision::plain(
            FullReply::Conflict {
                id: change.id.clone(),
                current_revision: current,
            },
            expires_at,
        ));
    }
    if confirmed.is_none() {
        return Ok(Decision::plain(
            FullReply::Review {
                review: seal.review(change, &linked, pins, latest)?,
                review_until: latest,
                schedules: linked,
            },
            latest,
        ));
    }
    Ok(Decision {
        reply: FullReply::Applied {
            id: change.id.clone(),
            revision: settled.revision,
            current_revision: settled.current_revision,
            receipt: settled.receipt,
            replay: settled.replay,
            deleted: settled.deleted,
        },
        until: expires_at,
        effect: effect.filter(|_| !settled.replay),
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
pub(crate) fn notebook2_fixture(
    home: &Path,
    target: &crate::personal_uia_grant::Target,
    sharing_revision: Option<std::num::NonZeroU64>,
    action: FullAction,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    use harw_protocol::uia::CoordinatorRef;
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
            directory: Arc::new(owner.dir.try_clone()?),
        };
        let request = AssistantNotebook2Request {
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
        source.notebook2(
            opened,
            owner.record,
            target.member(),
            &request,
            // One key for all calls of a test, like one running process.
            &[7; 32],
            owner.grant.expires_at,
            attached,
        )
    })
}

#[cfg(test)]
mod full_tests {
    use super::*;
    use harw_knowledge::workbench::{
        assistant::{AssistantScope, Notebook},
        topic::{TopicChange, TopicContent, TopicState},
    };
    use harw_ops::workbench::agenda::{Agenda, Plan};
    use harw_types::DeviceId;
    use serde_json::json;
    use std::{
        cell::{Cell, RefCell},
        num::NonZeroU64,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A device whose releases and stores are set by the test.
    #[derive(Default)]
    struct Released {
        /// The memory release lets this device save.
        saves: bool,
        /// Name of a fact and the change that wrote it.
        facts: RefCell<Vec<(String, String)>>,
        forgotten: RefCell<Vec<String>>,
        written: Cell<usize>,
    }

    impl Released {
        fn remembers(self, fact: &str) -> Self {
            self.facts
                .borrow_mut()
                .push((fact.to_owned(), "owner".to_owned()));
            self
        }
    }

    impl Desk for Released {
        fn scope(&self) -> ContentDigest {
            ContentDigest::of(b"instance")
        }

        fn remember(
            &self,
            pick: &MemoryPick,
            _: &str,
            mutation: &str,
            confirm: Option<&str>,
        ) -> Result<Value, HostError> {
            if !self.saves {
                return Err(HostError::Revoked);
            }
            let mut facts = self.facts.borrow_mut();
            if let Some((_, known)) = facts.iter().find(|(fact, _)| *fact == pick.fact) {
                return if known == mutation {
                    Ok(json!({"state": "replayed", "record_revision": 1}))
                } else {
                    Err(HostError::Revoked)
                };
            }
            match confirm {
                None => Ok(json!({"record_revision": 1, "confirmation": "reviewed"})),
                Some("reviewed") => {
                    facts.push((pick.fact.clone(), mutation.to_owned()));
                    self.written.set(self.written.get() + 1);
                    Ok(json!({"state": "applied", "record_revision": 1}))
                }
                Some(_) => Err(HostError::Revoked),
            }
        }

        fn task(
            &self,
            _: &planning::Grant,
            _: &NoteRef,
            _: &str,
            _: bool,
        ) -> Result<Converted, HostError> {
            Err(HostError::Revoked)
        }
    }

    impl Reach for Released {
        fn current(
            &self,
            state: &State,
            target: &LinkTarget,
        ) -> Option<(u64, Option<ContentDigest>)> {
            match target {
                LinkTarget::Note { id } => Some((state.notes.get(id)?.content_revision()?, None)),
                LinkTarget::Memory { fact, .. } => {
                    let known = self.facts.borrow().iter().any(|(name, _)| name == fact);
                    (known && !self.gone(state, target)).then_some((1, None))
                }
                LinkTarget::Goal { .. } => Some((4, Some(ContentDigest::of(b"goal")))),
                _ => None,
            }
        }

        fn gone(&self, _: &State, target: &LinkTarget) -> bool {
            matches!(target, LinkTarget::Memory { fact, .. }
                if self.forgotten.borrow().contains(fact))
        }

        fn shows(&self, space: &str, fact: &str) -> bool {
            space == "home" && self.facts.borrow().iter().any(|(name, _)| name == fact)
        }

        fn planned(&self, _: &State, goal: bool, handle: &str) -> Option<LinkTarget> {
            (goal && handle == GOAL).then(|| LinkTarget::Goal {
                project: ContentDigest::of(b"project"),
                id: "privategoal".into(),
            })
        }
    }

    const GOAL: &str = "0123456789abcdef";

    struct Fixture {
        state: State,
        device: Released,
        /// The process ends after the effect and before the save.
        interrupted: bool,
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
                device: Released::default(),
                interrupted: false,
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
            let Decision {
                reply: result,
                effect,
                ..
            } = match &action {
                FullAction::Preview { change } => decide(
                    &mut state,
                    &seal,
                    &self.device,
                    change,
                    None,
                    self.now,
                    self.expires_at,
                )?,
                FullAction::Apply {
                    change,
                    review,
                    review_until,
                } => {
                    let confirmed = Some((review.as_str(), *review_until));
                    decide(
                        &mut state,
                        &seal,
                        &self.device,
                        change,
                        confirmed,
                        self.now,
                        self.expires_at,
                    )?
                }
                read_only => Decision::plain(
                    read(&state, self.scope, &self.binding, true, &[7; 32], read_only)?,
                    self.expires_at,
                ),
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
                if let Some(effect) = &effect {
                    effect.run(&self.device, &state, &self.binding)?;
                }
                if self.interrupted {
                    return Err("interrupted".into());
                }
                self.state = state;
            } else if effect.is_some() {
                return Err("an effect without a fresh change".into());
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

    fn point(target: AssistantNoteTarget, topic: bool) -> Edit {
        Edit::Link {
            target,
            source: false,
            topic,
        }
    }

    fn note(id: &str) -> AssistantNoteTarget {
        AssistantNoteTarget::Note { id: id.into() }
    }

    fn memory(fact: &str) -> AssistantNoteTarget {
        AssistantNoteTarget::Memory {
            space: "home".into(),
            fact: fact.into(),
        }
    }

    fn remove(link: AssistantNoteLinkRef, topic: bool) -> Edit {
        Edit::Unlink { link, topic }
    }

    fn protected(reply: &FullReply) -> bool {
        matches!(reply, FullReply::Protected { .. })
    }

    impl Fixture {
        /// Apply and repeat the exact confirmed request.
        fn twice(&mut self, change: &AssistantNotebook2Change) -> TestResult {
            let (review, review_until) = self.preview(change)?;
            let apply = || FullAction::Apply {
                change: change.clone(),
                review: review.clone(),
                review_until,
            };
            let FullReply::Applied {
                receipt,
                replay: false,
                deleted: false,
                ..
            } = self.call(apply())?
            else {
                return Err("not applied".into());
            };
            let before = serde_json::to_vec(&self.state)?;
            assert!(matches!(
                self.call(apply())?,
                FullReply::Applied { receipt: stored, replay: true, .. } if stored == receipt
            ));
            assert_eq!(serde_json::to_vec(&self.state)?, before);
            Ok(())
        }

        fn second(&mut self) -> TestResult {
            let mut create = change(0, Edit::Save { content: content() }, None);
            create.id = "hotel".into();
            self.apply(&create)?;
            Ok(())
        }

        fn try_out(&mut self, expected: u64, edit: Edit) -> TestResult<FullReply> {
            self.call(FullAction::Preview {
                change: change(expected, edit, None),
            })
        }

        fn links(&self) -> TestResult<usize> {
            let key = WorkId::try_from_str("trip")?;
            Ok(self.state.notes.get(&key).ok_or("note")?.links.len())
        }
    }

    #[test]
    fn a_link_and_its_removal_are_reviewed_and_repeatable() -> TestResult {
        let mut fixture = Fixture::created()?;
        fixture.second()?;
        fixture.twice(&change(1, point(note("hotel"), false), None))?;
        assert_eq!(fixture.links()?, 1);
        let gone = AssistantNoteLinkRef::Target {
            target: note("hotel"),
        };
        fixture.twice(&change(2, remove(gone.clone(), false), None))?;
        assert_eq!(fixture.links()?, 0);
        // Another removal at the same revision is not the recorded one.
        let other = AssistantNoteLinkRef::Withdrawn { link: None };
        assert!(matches!(
            fixture.try_out(2, remove(other, false))?,
            FullReply::Conflict {
                current_revision: Some(3),
                ..
            }
        ));
        assert!(protected(&fixture.try_out(3, remove(gone, false))?));
        let goal = AssistantNoteTarget::Goal { id: GOAL.into() };
        fixture.twice(&change(3, point(goal, false), None))?;
        assert_eq!(fixture.links()?, 1);
        Ok(())
    }

    #[test]
    fn a_missing_a_hidden_and_a_setup_target_give_the_same_answer() -> TestResult {
        let mut fixture = Fixture::created()?;
        fixture.device = Released::default().remembers("shown");
        let receipt = ContentDigest::of(b"bootstrap");
        let setup = format!("setup-{receipt}");
        fixture.state.notes.apply(
            &WorkId::try_from_str(&setup)?,
            0,
            NoteChange::Create {
                author: Author::Setup { receipt },
                content: super::super::setup_content(receipt),
            },
            fixture.now,
        )?;
        for target in [
            note("none"),
            note("trip"),
            note(&setup),
            memory("hidden"),
            AssistantNoteTarget::Goal { id: "f".repeat(16) },
            AssistantNoteTarget::Task { id: GOAL.into() },
            AssistantNoteTarget::Evidence {
                schedule: "foreign".into(),
                run: WorkId::try_from_str("work:1")?,
            },
        ] {
            assert!(protected(
                &fixture.try_out(1, point(target.clone(), false))?
            ));
            let link = AssistantNoteLinkRef::Target { target };
            assert!(protected(&fixture.try_out(1, remove(link, false))?));
        }
        fixture.twice(&change(1, point(memory("shown"), false), None))?;
        // A stored link to a hidden fact is not confirmed by its name either.
        fixture.device = Released::default();
        let link = AssistantNoteLinkRef::Target {
            target: memory("shown"),
        };
        assert!(protected(&fixture.try_out(2, remove(link, false))?));
        let FullReply::Note { links, .. } = fixture.call(get())? else {
            return Err("no note".into());
        };
        let row = links.first().ok_or("link")?;
        let link = AssistantNoteLinkRef::Row {
            link: row.kind,
            target: row.target.clone().ok_or("handle")?,
        };
        fixture.twice(&change(2, remove(link, false), None))?;
        assert_eq!(fixture.links()?, 0);
        Ok(())
    }

    #[test]
    fn only_a_single_withdrawn_link_can_be_named_without_its_target() -> TestResult {
        let mut fixture = Fixture::created()?;
        fixture.device = Released::default().remembers("one").remembers("two");
        for (fact, expected) in [("one", 1), ("two", 2)] {
            fixture.apply(&change(expected, point(memory(fact), false), None))?;
        }
        let withdrawn = || {
            let link = Some(AssistantNoteLinkKind::Memory);
            remove(AssistantNoteLinkRef::Withdrawn { link }, false)
        };
        let conflict = |reply: FullReply| matches!(reply, FullReply::Conflict { .. });
        assert!(conflict(fixture.try_out(3, withdrawn())?));
        fixture.device.forgotten.borrow_mut().push("one".into());
        fixture.twice(&change(3, withdrawn(), None))?;
        let key = WorkId::try_from_str("trip")?;
        let left = &fixture.state.notes.get(&key).ok_or("note")?.links;
        assert!(matches!(
            left[..],
            [Link { target: Some(LinkTarget::Memory { ref fact, .. }), .. }] if fact == "two"
        ));
        fixture
            .device
            .facts
            .borrow_mut()
            .push(("three".into(), "owner".into()));
        fixture.apply(&change(4, point(memory("three"), false), None))?;
        fixture
            .device
            .forgotten
            .borrow_mut()
            .extend(["two".to_owned(), "three".to_owned()]);
        assert!(conflict(fixture.try_out(5, withdrawn())?));
        Ok(())
    }

    #[test]
    fn a_review_covers_the_linked_revision() -> TestResult {
        let mut fixture = Fixture::created()?;
        fixture.second()?;
        let link = change(1, point(note("hotel"), false), None);
        let (review, review_until) = fixture.preview(&link)?;
        let mut later = content();
        later.text = "Another hotel".into();
        let mut edit = change(1, Edit::Save { content: later }, None);
        edit.id = "hotel".into();
        fixture.apply(&edit)?;
        assert!(matches!(
            fixture.call(FullAction::Apply {
                change: link,
                review,
                review_until,
            })?,
            FullReply::Conflict { .. }
        ));
        assert_eq!(fixture.links()?, 0);
        Ok(())
    }

    #[test]
    fn a_topic_is_linked_until_it_is_closed() -> TestResult {
        let mut fixture = Fixture::created()?;
        let topic = WorkId::try_from_str("offers")?;
        let save = TopicChange::Save {
            content: TopicContent {
                title: "Offers".into(),
                objective: "Find the best offer".into(),
                questions: Vec::new(),
                hypotheses: Vec::new(),
                baseline: None,
                gaps: Vec::new(),
                next_review_at: None,
                stopping: Vec::new(),
            },
        };
        fixture
            .state
            .notes
            .change_topic(&topic, 0, save, fixture.now)?;
        let on_topic = |expected, edit| AssistantNotebook2Change {
            id: "offers".into(),
            ..change(expected, edit, None)
        };
        fixture.twice(&on_topic(1, point(note("trip"), true)))?;
        // The device sees the topic in the relations of the note.
        let read = FullAction::Relations { id: "trip".into() };
        assert!(matches!(
            fixture.call(read)?,
            FullReply::Relations { rows, .. } if rows.len() == 1 && rows[0].id == "offers"
        ));
        let trip = || AssistantNoteLinkRef::Target {
            target: note("trip"),
        };
        fixture.twice(&on_topic(2, remove(trip(), true)))?;
        let change_topic = TopicChange::SetState {
            state: TopicState::Closed,
        };
        fixture
            .state
            .notes
            .change_topic(&topic, 3, change_topic, fixture.now)?;
        let change = on_topic(4, point(note("trip"), true));
        assert!(protected(&fixture.call(FullAction::Preview { change })?));
        let mut missing = on_topic(1, point(note("trip"), true));
        missing.id = "none".into();
        assert!(matches!(
            fixture.call(FullAction::Preview { change: missing })?,
            FullReply::Conflict {
                current_revision: None,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_note_becomes_one_fact_and_a_lost_save_only_adds_the_link() -> TestResult {
        let edit = || Edit::Remember {
            space: "home".into(),
            fact: "trip".into(),
        };
        let mut fixture = Fixture::created()?;
        // The notebook release alone never allows it.
        assert!(protected(&fixture.try_out(1, edit())?));
        fixture.device.saves = true;
        let wanted = change(1, edit(), None);
        let (review, review_until) = fixture.preview(&wanted)?;
        assert_eq!(fixture.device.written.get(), 0);
        assert_eq!(fixture.links()?, 0);
        let apply = || FullAction::Apply {
            change: wanted.clone(),
            review: review.clone(),
            review_until,
        };
        fixture.device.saves = false;
        assert!(protected(&fixture.call(apply())?));
        fixture.device.saves = true;
        fixture.interrupted = true;
        assert!(fixture.call(apply()).is_err());
        assert_eq!((fixture.device.written.get(), fixture.links()?), (1, 0));
        fixture.interrupted = false;
        for repeated in [false, true] {
            assert!(matches!(
                fixture.call(apply())?,
                FullReply::Applied { revision: 2, replay, .. } if replay == repeated
            ));
            assert_eq!((fixture.device.written.get(), fixture.links()?), (1, 1));
        }
        // Another note cannot take over the name of the fact.
        fixture.second()?;
        let mut other = change(1, edit(), None);
        other.id = "hotel".into();
        assert!(protected(
            &fixture.call(FullAction::Preview { change: other })?
        ));
        Ok(())
    }

    #[test]
    fn a_conversion_waits_for_the_choice_and_the_current_revision() -> TestResult {
        let mut fixture = Fixture::created()?;
        fixture.device.saves = true;
        let binding = fixture.binding.clone();
        fixture.remind("one", binding)?;
        let edit = || Edit::Remember {
            space: "home".into(),
            fact: "trip".into(),
        };
        assert!(matches!(
            fixture.try_out(1, edit())?,
            FullReply::ChoiceRequired { .. }
        ));
        let kept = Some(AssistantScheduleChoice::Detach);
        fixture.twice(&change(1, edit(), kept))?;
        assert_eq!(fixture.device.written.get(), 1);
        assert_eq!(fixture.status("one")?, Status::Scheduled);
        let stale = Edit::Remember {
            space: "home".into(),
            fact: "other".into(),
        };
        assert!(matches!(
            fixture.try_out(1, stale)?,
            FullReply::Conflict {
                current_revision: Some(2),
                ..
            }
        ));
        // Without a planning release there is no plan for a task.
        let task = Edit::Task { objective: None };
        assert!(protected(&fixture.try_out(2, task)?));
        assert_eq!(fixture.device.written.get(), 1);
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
