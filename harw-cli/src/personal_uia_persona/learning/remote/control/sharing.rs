//! Notes of the assistant and the reviewed copies of its lessons in shared
//! spaces. The owner created those spaces and gave the rights elsewhere. A
//! share writes only the exact text of its review to one of them, and nothing
//! of it changes the learning state.

use harw_protocol::uia::{
    ASSISTANT_LEARNING_COPIES_PAGE, ASSISTANT_LEARNING_DESTINATION_NAMES,
    ASSISTANT_LEARNING_NOTES_PAGE, AssistantLearningConfidence, AssistantLearningCopyState,
    AssistantLearningDestination, AssistantLearningNote, AssistantLearningNoteAssertion,
    AssistantLearningNoteSource, AssistantLearningNoteState, AssistantLearningReader,
    AssistantLearningSharedCopy,
};
use harw_runtime::personal_persona::claim::{
    Assertion, Claim, ClaimSource, ClaimState, Confidence, Destination,
};

use super::super::super::sharing::{
    copy_stands, fact_name, remembered_source, shareable, wording,
};
use super::*;
use crate::personal_uia_memory::{
    SharedAuthor, SharedChange, SharedLessons, SharedRecord, SharedWithdrawal,
    shared_lesson_receipt, shared_lessons, shared_withdraw, shared_write,
};

/// One lesson with the text that would leave.
pub(super) struct Lesson {
    note: ContentDigest,
    fact: String,
    pub(super) text: String,
    sources: Vec<AssistantLearningNoteSource>,
}

/// What one share or withdrawal does, computed again for every step.
pub(super) struct Plan {
    space: String,
    pub(super) fact: String,
    /// Stored revision of the record, also of one that was taken back.
    pub(super) expected: u64,
    /// The note and the text of a share. None for a withdrawal.
    lesson: Option<Lesson>,
    /// What the review shows. None means that the copy cannot be read.
    pub(super) text: Option<String>,
    pub(super) readers: Vec<AssistantLearningReader>,
    until: Option<Timestamp>,
    pub(super) replaces: bool,
    pub(super) duplicate: bool,
    /// Binds the review to the space, its readers and the record.
    pub(super) basis: ContentDigest,
}

type Planned = Result<Plan, Outcome>;

fn refused(reason: Refusal) -> Planned {
    Err(Outcome::Refused { reason })
}

impl Control<'_> {
    fn author(&self) -> SharedAuthor<'_> {
        SharedAuthor {
            home: self.home,
            catalog: self.device.record,
            member: self.device.member,
        }
    }

    fn source_remembered(&self, claim: &Claim) -> bool {
        remembered_source(
            self.directory,
            &self.device.record.canonical_session,
            claim,
        )
    }

    /// What waits for the owner comes first, then the newest note. Expired
    /// ones stay in the list, so that the positions hold for one generation.
    pub(super) fn notes(&self, offset: u16) -> Result<Outcome, HostError> {
        let start = usize::from(offset);
        let mut notes: Vec<_> = self.state.claims().iter().collect();
        notes.sort_by_key(|(id, claim)| {
            (
                claim.state == ClaimState::Active,
                std::cmp::Reverse(claim.observed_at),
                **id,
            )
        });
        let total = notes.len();
        let rows: Vec<_> = notes
            .into_iter()
            .skip(start)
            .take(ASSISTANT_LEARNING_NOTES_PAGE)
            .map(|(id, claim)| self.note(*id, claim))
            .collect();
        let end = start + rows.len();
        Ok(Outcome::Notes {
            next_offset: (!rows.is_empty() && end < total)
                .then(|| position(end))
                .transpose()?,
            rows,
        })
    }

    fn note(&self, id: ContentDigest, claim: &Claim) -> AssistantLearningNote {
        AssistantLearningNote {
            id,
            field: claim.field.clone(),
            text: claim.text.clone(),
            reason: claim.reason.clone(),
            sources: sources_to_wire(claim),
            assertion: match claim.assertion {
                Assertion::Stated => AssistantLearningNoteAssertion::Stated,
                Assertion::Observed => AssistantLearningNoteAssertion::Observed,
                Assertion::Guess => AssistantLearningNoteAssertion::Guess,
            },
            scope: scope_to_wire(claim.scope),
            project: claim.project.clone(),
            confidence: claim.confidence.map(|confidence| match confidence {
                Confidence::Low => AssistantLearningConfidence::Low,
                Confidence::Medium => AssistantLearningConfidence::Medium,
                Confidence::High => AssistantLearningConfidence::High,
            }),
            observed_at: self.past(claim.observed_at),
            valid_until: claim.valid_until,
            expired: claim.expired(self.now),
            sensitivity: sensitivity_to_wire(claim.sensitivity),
            for_model: claim.destination == Destination::Model,
            state: match claim.state {
                ClaimState::Proposed => AssistantLearningNoteState::Proposed,
                ClaimState::Active => AssistantLearningNoteState::Active,
            },
            shareable: shareable(&self.state, claim, self.now) && self.source_remembered(claim),
        }
    }

    /// An unreadable store is an error. It must never look like an empty one.
    pub(super) fn sharing(&self, offset: u16) -> Result<Outcome, HostError> {
        self.sharing_page(offset, &shared_lessons(&self.author())?)
    }

    pub(super) fn sharing_page(
        &self,
        offset: u16,
        lessons: &SharedLessons,
    ) -> Result<Outcome, HostError> {
        let destinations = if offset == 0 {
            lessons
                .destinations
                .iter()
                .map(|destination| {
                    let readers = readers(lessons, &destination.space);
                    Ok(AssistantLearningDestination {
                        space: destination.space.clone(),
                        until: destination.until,
                        readers: readers
                            .iter()
                            .take(ASSISTANT_LEARNING_DESTINATION_NAMES)
                            .map(|reader| reader.instance.clone())
                            .collect(),
                        reader_count: position(readers.len())?,
                    })
                })
                .collect::<Result<Vec<_>, HostError>>()?
        } else {
            Vec::new()
        };
        let start = usize::from(offset);
        let copies: Vec<_> = lessons
            .copies
            .iter()
            .skip(start)
            .take(ASSISTANT_LEARNING_COPIES_PAGE)
            .map(|copy| AssistantLearningSharedCopy {
                space: copy.space.clone(),
                fact: copy.fact.clone(),
                revision: copy.revision,
                updated: copy.updated.min(self.now),
                text: copy.text.as_ref().map(|text| text.to_string()),
                state: if copy_stands(
                    &self.state,
                    self.directory,
                    &self.device.record.canonical_session,
                    copy.source,
                    self.now,
                ) {
                    AssistantLearningCopyState::Current
                } else {
                    AssistantLearningCopyState::SourceChanged
                },
            })
            .collect();
        let end = start + copies.len();
        Ok(Outcome::Sharing {
            destinations,
            next_offset: (!copies.is_empty() && end < lessons.copies.len())
                .then(|| position(end))
                .transpose()?,
            copies,
        })
    }

    pub(super) fn preview_share(&self, change: &Change) -> Result<Outcome, HostError> {
        let plan = match self.plan(change)? {
            Ok(plan) => plan,
            Err(outcome) => return Ok(outcome),
        };
        Ok(Outcome::ShareReview {
            review: self.review(change, self.until, Some(plan.basis))?,
            review_until: self.until,
            space: plan.space,
            text: plan.text,
            readers: plan.readers,
            until: plan.until,
            sources: plan.lesson.map(|lesson| lesson.sources).unwrap_or_default(),
            replaces: plan.replaces,
            duplicate: plan.duplicate,
        })
    }

    fn plan(&self, change: &Change) -> Result<Planned, HostError> {
        match change {
            Change::Share { note, space, text } => {
                let lesson = match self.lesson(*note, text.as_deref())? {
                    Ok(lesson) => lesson,
                    Err(reason) => return Ok(refused(reason)),
                };
                self.plan_share(lesson, space, &shared_lessons(&self.author())?)
            }
            Change::Unshare {
                space,
                fact,
                revision,
            } => self.plan_unshare(space, fact, *revision, &shared_lessons(&self.author())?),
            _ => Err(HostError::Revoked),
        }
    }

    /// The lesson as it may leave now, decided without the shared store.
    pub(super) fn lesson(
        &self,
        note: ContentDigest,
        text: Option<&str>,
    ) -> Result<Result<Lesson, Refusal>, HostError> {
        let Some(claim) = self
            .state
            .claims()
            .get(&note)
            .filter(|claim| shareable(&self.state, claim, self.now))
        else {
            return Ok(Err(Refusal::NotShareable));
        };
        if !self.source_remembered(claim) {
            return Ok(Err(Refusal::SourceExcluded));
        }
        let Some(text) = wording(&self.state, claim, text) else {
            return Ok(Err(Refusal::NotShareable));
        };
        Ok(Ok(Lesson {
            note,
            fact: fact_name(self.device.record, note)?,
            text,
            sources: sources_to_wire(claim),
        }))
    }

    pub(super) fn plan_share(
        &self,
        lesson: Lesson,
        space: &str,
        lessons: &SharedLessons,
    ) -> Result<Planned, HostError> {
        let Some(destination) = lessons
            .destinations
            .iter()
            .find(|destination| destination.space == space)
        else {
            return Ok(refused(Refusal::NoDestination));
        };
        let text = ContentDigest::of(lesson.text.as_bytes());
        let copy = lessons
            .copies
            .iter()
            .find(|copy| copy.space == space && copy.fact == lesson.fact);
        if copy.is_some_and(|copy| copy.digest == text) {
            return Ok(Err(Outcome::Unchanged {}));
        }
        let expected = destination
            .revisions
            .get(&lesson.fact)
            .copied()
            .unwrap_or_default();
        Ok(Ok(Plan {
            space: space.to_owned(),
            fact: lesson.fact.clone(),
            expected,
            text: Some(lesson.text.clone()),
            readers: readers(lessons, space).to_vec(),
            until: destination.until,
            replaces: copy.is_some(),
            duplicate: destination
                .texts
                .iter()
                .any(|(fact, digest)| *fact != lesson.fact && *digest == text),
            basis: digest(&(
                "harw.personal-uia.learning-control.share-basis/v1",
                destination.proof,
                &lesson.fact,
                expected,
                text,
            ))?,
            lesson: Some(lesson),
        }))
    }

    /// Needs neither a live write right nor the note or its conversation.
    pub(super) fn plan_unshare(
        &self,
        space: &str,
        fact: &str,
        revision: u64,
        lessons: &SharedLessons,
    ) -> Result<Planned, HostError> {
        let Some(copy) = lessons.copies.iter().find(|copy| {
            copy.space == space && copy.fact == fact && copy.revision == revision
        }) else {
            return Ok(refused(Refusal::DestinationChanged));
        };
        let readers = readers(lessons, space);
        Ok(Ok(Plan {
            space: space.to_owned(),
            fact: fact.to_owned(),
            expected: revision,
            lesson: None,
            text: copy.text.as_ref().map(|text| text.to_string()),
            readers: readers.to_vec(),
            until: None,
            replaces: false,
            duplicate: false,
            basis: digest(&(
                "harw.personal-uia.learning-control.unshare-basis/v1",
                readers,
                fact,
                revision,
                copy.digest,
            ))?,
        }))
    }

    /// `id` and `content` are the ones of the request, as for every change.
    pub(super) fn apply_share(
        &self,
        request: &Apply<'_>,
        id: ContentDigest,
        content: ContentDigest,
        latest: Timestamp,
        live: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        let author = self.author();
        let change = SharedChange { id, content };
        let receipt = digest(&(
            "harw.personal-uia.learning-control.shared-receipt/v1",
            id,
            content,
        ))?;
        let shared = |revision: NonZeroU64, replayed| Outcome::Shared {
            revision: revision.get(),
            receipt,
            replayed,
        };
        // A lost answer is found before anything else can refuse it.
        if let Some(revision) = shared_lesson_receipt(&author, &change)? {
            return Ok(shared(revision, true));
        }
        if request.expected != self.state.generation {
            return Ok(Outcome::Conflict {});
        }
        let plan = match self.plan(request.change)? {
            Ok(plan) => plan,
            Err(outcome) => return Ok(outcome),
        };
        if request.review_until <= self.now || request.review_until > latest {
            return Err(HostError::Revoked);
        }
        let review = self.review(request.change, request.review_until, Some(plan.basis))?;
        if !bool::from(request.review.as_bytes().ct_eq(review.as_bytes())) {
            return Ok(Outcome::Refused {
                reason: Refusal::DestinationChanged,
            });
        }
        let live = || {
            if live() && Timestamp::now() < request.review_until {
                Ok(())
            } else {
                Err(HostError::Revoked)
            }
        };
        // An uncertain write is an error here and is never repeated. The
        // request ID finds its result later. The shared store is locked while
        // it asks again, so nothing below may open it.
        let revision = match &plan.lesson {
            Some(lesson) => shared_write(
                &author,
                &plan.space,
                SharedRecord {
                    fact: &plan.fact,
                    expected_revision: plan.expected,
                    text: &lesson.text,
                    source: lesson.note,
                    change,
                },
                || {
                    live()?;
                    self.lesson_stands(lesson.note)
                },
            )?,
            None => shared_withdraw(
                &author,
                &plan.space,
                SharedWithdrawal {
                    fact: &plan.fact,
                    expected_revision: plan.expected,
                    change,
                },
                live,
            )?,
        };
        Ok(shared(revision, false))
    }

    /// The same state and an included conversation, while neither can change.
    pub(super) fn lesson_stands(&self, note: ContentDigest) -> Result<(), HostError> {
        let record = self.device.record;
        store::with_current_snapshot(self.directory, record, &self.snapshot, || {
            let (_, state) = store::peek_learning(self.directory, record)?;
            let stands = state.generation == self.state.generation
                && state.claims().get(&note).is_some_and(|claim| {
                    shareable(&state, claim, Timestamp::now()) && self.source_remembered(claim)
                });
            stands.then_some(()).ok_or(HostError::Revoked)
        })
    }
}

fn readers<'a>(lessons: &'a SharedLessons, space: &str) -> &'a [AssistantLearningReader] {
    lessons
        .readers
        .get(space)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// Only the kinds. No message, work or receipt leaves with a note.
fn sources_to_wire(claim: &Claim) -> Vec<AssistantLearningNoteSource> {
    claim
        .sources
        .iter()
        .map(|source| match source {
            ClaimSource::OwnerEntry {} => AssistantLearningNoteSource::OwnerEntry,
            ClaimSource::OwnerMessage { .. } => AssistantLearningNoteSource::OwnerMessage,
            ClaimSource::VerifiedWork { .. } => AssistantLearningNoteSource::VerifiedWork,
        })
        .collect()
}
